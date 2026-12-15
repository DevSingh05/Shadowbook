//! `evaluate-l4`: on an order-level capture, score the queue estimator and the counted queue
//! side by side against what really happened to every order (issue #48).
//!
//! An order-level capture shows every real order's whole life, so each one can be the truth for
//! a paper twin placed at the same price at the same moment. The estimator sees only what the
//! public feed would show (books, top of book, trades), exactly as `evaluate` feeds it. The
//! counted queue additionally sees the order-level book, as the engine does when fed `l4Book`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::Context;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use sb_core::{L4Book, MarketEvent, OrderChange, Side, TimeMs};
use sb_engine::EngineConfig;
use sb_feed::config::CoreConfig;
use sb_feed::replay::Replay;
use serde_json::{Value, json};

use crate::evaluate::{RealOrder, SimResult, grid, run_grid, simulate_with};
use crate::metrics::{self, Case, Score};

/// What the loader kept and why the rest was left out.
#[derive(Debug, Default)]
pub struct L4Stats {
    pub coin: String,
    /// Market events in the capture.
    pub events: usize,
    pub snapshot_orders: usize,
    pub order_changes: usize,
    /// Changes to orders older than the snapshot (the capture cannot place them in a queue).
    pub unknown_orders: u64,
    pub orders_seen: usize,
    pub excl_short_lived: usize,
    pub excl_not_visible: usize,
    pub excl_open_at_end: usize,
    pub excl_sampled_out: usize,
    pub included: usize,
}

struct Live {
    side: Side,
    px: Decimal,
    orig: Decimal,
    cur: Decimal,
    t0: TimeMs,
    visible: bool,
    fills: Vec<(TimeMs, Decimal)>,
}

/// Whether `px` is inside the `depth` best prices of its side.
fn visible(book: &L4Book, side: Side, px: Decimal, depth: usize) -> bool {
    let levels = book.levels(side, depth);
    match levels.last() {
        Some(worst) if levels.len() == depth => match side {
            Side::Bid => px >= worst.px,
            Side::Ask => px <= worst.px,
        },
        _ => true,
    }
}

/// Reads a capture and turns every order placed in it, and finished before its end, into a
/// [`RealOrder`]. Orders shorter than `min_life_ms` or placed outside the 20 visible levels are
/// left out (the public feed could not have shown a twin's price); at most `max_orders` are
/// kept, evenly spread over the capture.
pub fn load(
    path: &Path,
    min_life_ms: u64,
    max_orders: usize,
) -> anyhow::Result<(Vec<MarketEvent>, Vec<RealOrder>, L4Stats)> {
    let mut replay = Replay::open(path, CoreConfig::default())
        .with_context(|| format!("opening {}", path.display()))?;
    let events: Vec<MarketEvent> = replay
        .by_ref()
        .collect::<Result<_, _>>()
        .with_context(|| format!("reading {}", path.display()))?;
    let mut st = L4Stats {
        events: events.len(),
        unknown_orders: replay.stats().l4_unknown_orders,
        ..L4Stats::default()
    };
    let mut book = L4Book::default();
    let mut live: HashMap<u64, Live> = HashMap::new();
    let mut done: Vec<RealOrder> = Vec::new();
    for ev in &events {
        match ev {
            MarketEvent::OrderBook {
                coin, bids, asks, ..
            } => {
                st.coin = coin.clone();
                st.snapshot_orders = bids.len() + asks.len();
                book = L4Book::from_orders(bids, asks);
            }
            MarketEvent::OrderDiffs { time_ms, diffs, .. } => {
                for d in diffs {
                    st.order_changes += 1;
                    match &d.change {
                        OrderChange::New { sz, .. } => {
                            st.orders_seen += 1;
                            live.insert(
                                d.oid,
                                Live {
                                    side: d.side,
                                    px: d.px,
                                    orig: *sz,
                                    cur: *sz,
                                    t0: *time_ms,
                                    visible: visible(&book, d.side, d.px, 20),
                                    fills: Vec::new(),
                                },
                            );
                        }
                        OrderChange::Reduce { new_sz, filled } => {
                            if let Some(l) = live.get_mut(&d.oid) {
                                let removed = (l.cur - *new_sz).max(Decimal::ZERO);
                                if *filled && removed > Decimal::ZERO {
                                    l.fills.push((*time_ms, removed));
                                }
                                l.cur = *new_sz;
                                if new_sz.is_zero()
                                    && let Some(l) = live.remove(&d.oid)
                                {
                                    if *time_ms - l.t0 < min_life_ms {
                                        st.excl_short_lived += 1;
                                    } else if !l.visible {
                                        st.excl_not_visible += 1;
                                    } else {
                                        done.push(RealOrder {
                                            oid: d.oid,
                                            side: l.side,
                                            px: l.px,
                                            orig_sz: l.orig,
                                            // The twin joins after the block that placed the real
                                            // order, as an engine command arriving then would: a
                                            // taker earlier in that block never saw either.
                                            t0: l.t0 + 1,
                                            end: if *filled {
                                                *time_ms
                                            } else {
                                                // Gone before the block's trades ran.
                                                time_ms.saturating_sub(1)
                                            },
                                            fills: l.fills,
                                            maker: None,
                                        });
                                    }
                                }
                            }
                        }
                    }
                    book.apply(d);
                }
            }
            _ => {}
        }
    }
    st.excl_open_at_end = live.len();
    done.sort_by_key(|o| (o.t0, o.oid));
    if done.len() > max_orders && max_orders > 0 {
        let step = done.len() as f64 / max_orders as f64;
        let keep: Vec<RealOrder> = (0..max_orders)
            .map(|i| done[(i as f64 * step) as usize].clone())
            .collect();
        st.excl_sampled_out = done.len() - keep.len();
        done = keep;
    }
    st.included = done.len();
    Ok((events, done, st))
}

fn cases(orders: &[RealOrder], res: &[SimResult], touch: Option<bool>) -> Vec<Case> {
    orders
        .iter()
        .zip(res)
        .filter(|(_, r)| touch.is_none_or(|t| r.1 == t))
        .map(|(o, r)| {
            let filled: Decimal = o.fills.iter().map(|f| f.1).sum();
            Case {
                orig_sz: o.orig_sz.to_f64().unwrap_or(0.0),
                t0: o.t0,
                real: metrics::Outcome {
                    filled_sz: filled.to_f64().unwrap_or(0.0),
                    first_fill: o.fills.first().map(|f| f.0),
                },
                pred: r.0,
            }
        })
        .collect()
}

fn row(name: &str, s: &Score) -> String {
    let ttf = s
        .ttf_abs_median_s
        .map_or("-".to_string(), |x| format!("{x:.2}"));
    format!(
        "| {name} | {} | {:.1} % | {:.1} % | {} | {} | **{}** ({:.1} %) | {:.3} | {ttf} |",
        s.n,
        s.real_fill_rate * 100.0,
        s.pred_fill_rate * 100.0,
        s.false_fills,
        s.missed_fills,
        s.false_fills + s.missed_fills,
        s.brier * 100.0,
        s.size_err,
    )
}

fn score_json(s: &Score) -> Value {
    json!({
        "n": s.n, "real_fill_rate": s.real_fill_rate, "pred_fill_rate": s.pred_fill_rate,
        "false_fills": s.false_fills, "missed_fills": s.missed_fills, "error_rate": s.brier,
        "size_err": s.size_err, "ttf_abs_median_s": s.ttf_abs_median_s,
    })
}

/// Scores both modes on every capture and prints a Markdown table per capture.
pub fn run(
    files: &[PathBuf],
    late_ms: u64,
    min_life_ms: u64,
    max_orders: usize,
    sweep: bool,
    json_out: Option<&Path>,
) -> anyhow::Result<()> {
    let mut report = serde_json::Map::new();
    for path in files {
        let (events, orders, st) = load(path, min_life_ms, max_orders)?;
        let params = EngineConfig::default().queue_params(&st.coin);
        let est = simulate_with(&events, &orders, params, late_ms, false, false);
        let exact = simulate_with(&events, &orders, params, late_ms, false, true);
        println!("\n### {} ({})\n", st.coin, path.display());
        println!("{st:#?}\n");
        println!(
            "| Model | Orders | Really filled | Predicted filled | False fills | Missed fills | Errors | Size error | Median time-to-fill error (s) |"
        );
        println!("|---|---|---|---|---|---|---|---|---|");
        let mut entry = serde_json::Map::new();
        for (subset, touch) in [
            ("all", None),
            ("touch", Some(true)),
            ("behind", Some(false)),
        ] {
            let e = metrics::score(&cases(&orders, &est, touch));
            let x = metrics::score(&cases(&orders, &exact, touch));
            let never = (e.real_fill_rate * e.n as f64).round() as usize;
            println!(
                "| Never fills, {subset} | {} | | 0 % | 0 | {never} | **{never}** | | |",
                e.n
            );
            println!("{}", row(&format!("Estimator, {subset}"), &e));
            println!("{}", row(&format!("Counted queue, {subset}"), &x));
            entry.insert(
                subset.to_string(),
                json!({"never_fills_errors": never, "estimator": score_json(&e), "counted": score_json(&x)}),
            );
        }
        if sweep {
            // The estimator over every (cancel_share, churn_share), scored against what the real
            // orders did: order-level data as ground truth for the public-feed model.
            let points = grid();
            let results = run_grid(&events, &orders, late_ms);
            println!(
                "\n| Subset | Default ({}, {}) errors | Best (cancel_share, churn_share) | Best errors |",
                params.cancel_share, params.churn_share
            );
            println!("|---|---|---|---|");
            let mut sweep_json = serde_json::Map::new();
            for (subset, touch) in [
                ("all", None),
                ("touch", Some(true)),
                ("behind", Some(false)),
            ] {
                let errs = |r: &[SimResult]| {
                    let s = metrics::score(&cases(&orders, r, touch));
                    s.false_fills + s.missed_fills
                };
                let scored: Vec<usize> = results.iter().map(|r| errs(r)).collect();
                let (bi, best) = scored
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, e)| **e)
                    .map(|(i, e)| (i, *e))
                    .unwrap_or_default();
                let default = errs(&est);
                println!(
                    "| {subset} | {default} | ({}, {}) | {best} |",
                    points[bi].cancel_share, points[bi].churn_share
                );
                sweep_json.insert(subset.into(), json!({
                    "default_errors": default,
                    "best": {"cancel_share": points[bi].cancel_share.to_string(), "churn_share": points[bi].churn_share.to_string(), "errors": best},
                    "grid": points.iter().zip(&scored).map(|(p, e)| json!([p.cancel_share.to_string(), p.churn_share.to_string(), e])).collect::<Vec<_>>(),
                }));
            }
            entry.insert("sweep".into(), Value::Object(sweep_json));
        }
        report.insert(
            path.display().to_string(),
            json!({"coin": st.coin, "events": st.events, "orders": st.included, "unknown_orders": st.unknown_orders,
                   "order_changes": st.order_changes, "scores": entry}),
        );
    }
    if let Some(p) = json_out {
        std::fs::write(p, serde_json::to_string_pretty(&Value::Object(report))?)?;
    }
    Ok(())
}
