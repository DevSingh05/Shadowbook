//! Replays every `fixtures/ws/*.all.jsonl` recording and checks the event stream against the
//! raw frames.

use std::collections::{BTreeMap, HashMap};
use std::io::Cursor;
use std::path::PathBuf;

use rust_decimal::Decimal;
use sb_core::MarketEvent;
use sb_feed::config::CoreConfig;
use sb_feed::core::Signal;
use sb_feed::replay::{Pace, Replay, spawn_replay};
use serde_json::Value;

fn fixtures() -> Vec<PathBuf> {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/ws");
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .expect("fixtures/ws exists")
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.file_name()
                .is_some_and(|n| n.to_string_lossy().ends_with(".all.jsonl"))
        })
        .collect();
    files.sort();
    assert_eq!(files.len(), 4, "expected the four *.all.jsonl recordings");
    files
}

fn frames(path: &PathBuf) -> Vec<Value> {
    std::fs::read_to_string(path)
        .expect("readable fixture")
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).expect("json line")["msg"].clone())
        .collect()
}

fn replay_all(
    path: &PathBuf,
) -> (
    Vec<MarketEvent>,
    sb_feed::core::CoreStats,
    Vec<(u64, Signal)>,
) {
    let mut replay = Replay::open(path, CoreConfig::default()).expect("open");
    let mut events = Vec::new();
    for item in replay.by_ref() {
        events.push(item.expect("clean recording"));
    }
    (events, replay.stats().clone(), replay.signals().to_vec())
}

fn rank(e: &MarketEvent) -> u8 {
    match e {
        MarketEvent::Trade { .. } => 0,
        MarketEvent::Bbo { .. } => 1,
        MarketEvent::Book { .. } => 2,
        _ => 3,
    }
}

fn dec(v: &Value) -> Decimal {
    v.as_str().expect("string number").parse().expect("decimal")
}

/// `[bids, asks]` as `(px, sz)` pairs from a wire `levels` array.
fn wire_levels(levels: &Value) -> [Vec<(Decimal, Decimal)>; 2] {
    let side = |i: usize| {
        levels[i]
            .as_array()
            .expect("side")
            .iter()
            .map(|l| (dec(&l["px"]), dec(&l["sz"])))
            .collect::<Vec<_>>()
    };
    [side(0), side(1)]
}

fn assert_ordered(events: &[MarketEvent]) {
    let mut last: HashMap<String, (u64, u8)> = HashMap::new();
    let mut last_any = 0u64;
    for e in events {
        // Stronger than the contract: with one connection the stream is globally ordered too.
        assert!(
            e.time_ms() >= last_any,
            "global time went backwards at {e:?}"
        );
        last_any = e.time_ms();
        let Some(coin) = e.coin() else { continue };
        let (t, r) = (e.time_ms(), rank(e));
        if let Some(&(pt, pr)) = last.get(coin) {
            assert!(t >= pt, "{coin}: time went backwards: {pt} then {t}");
            if t == pt && r < 3 && pr < 3 {
                assert!(r >= pr, "{coin}: at {t} kind {r} came after kind {pr}");
            }
        }
        last.insert(coin.to_string(), (t, r));
    }
}

#[test]
fn ordering_holds_in_every_recording() {
    for path in fixtures() {
        let (events, stats, signals) = replay_all(&path);
        assert!(!events.is_empty());
        assert_ordered(&events);
        assert_eq!(stats.late_states_dropped, 0, "{path:?}");
        assert_eq!(stats.late_retimed, 0, "{path:?}");
        assert_eq!(stats.clock_retimed, 0, "{path:?}");
        assert_eq!(stats.kind_inversions, 0, "{path:?}");
        assert_eq!(stats.unparsed_frames, 0, "{path:?}");
        assert!(
            signals
                .iter()
                .all(|(_, s)| matches!(s, Signal::Pong | Signal::BookSnapshot { .. })),
            "{signals:?}"
        );
    }
}

#[test]
fn trade_and_bbo_counts_match_the_frames() {
    for path in fixtures() {
        let frames = frames(&path);
        let (events, stats, _) = replay_all(&path);
        let bbo_frames = frames.iter().filter(|f| f["channel"] == "bbo").count();
        // The first trades frame is the pre-subscription snapshot and is not replayed.
        let streamed: Vec<&Value> = frames
            .iter()
            .filter(|f| f["channel"] == "trades")
            .skip(1)
            .flat_map(|f| f["data"].as_array().expect("trades array"))
            .collect();
        let trades: Vec<&MarketEvent> = events
            .iter()
            .filter(|e| matches!(e, MarketEvent::Trade { .. }))
            .collect();
        let bbos = events
            .iter()
            .filter(|e| matches!(e, MarketEvent::Bbo { .. }))
            .count();
        assert_eq!(bbos, bbo_frames, "{path:?}");
        assert_eq!(trades.len(), streamed.len(), "{path:?}");
        assert_eq!(stats.duplicate_trades, 0);
        for (event, raw) in trades.iter().zip(&streamed) {
            let MarketEvent::Trade {
                time_ms,
                px,
                sz,
                tid,
                hash,
                aggressor,
                ..
            } = event
            else {
                unreachable!()
            };
            assert_eq!(*time_ms, raw["time"].as_u64().expect("time"));
            assert_eq!(*tid, raw["tid"].as_u64().expect("tid"));
            assert_eq!(*px, dec(&raw["px"]));
            assert_eq!(*sz, dec(&raw["sz"]));
            assert_eq!(hash, raw["hash"].as_str().expect("hash"));
            assert_eq!(aggressor.is_buy(), raw["side"] == "B");
        }
        // One Book per l2 frame (snapshot + diffs), nothing dropped.
        let l2_frames = frames.iter().filter(|f| f["channel"] == "l2").count();
        let books = events
            .iter()
            .filter(|e| matches!(e, MarketEvent::Book { .. }))
            .count();
        assert_eq!(books, l2_frames, "{path:?}");
    }
}

#[test]
fn diff_book_equals_every_l2book_snapshot() {
    for path in fixtures() {
        let frames = frames(&path);
        let (events, stats, _) = replay_all(&path);
        // The book in force at time T is the last Book event with time <= T.
        let books: BTreeMap<u64, [Vec<(Decimal, Decimal)>; 2]> = events
            .iter()
            .filter_map(|e| match e {
                MarketEvent::Book {
                    time_ms,
                    bids,
                    asks,
                    ..
                } => Some((
                    *time_ms,
                    [
                        bids.iter().map(|l| (l.px, l.sz)).collect(),
                        asks.iter().map(|l| (l.px, l.sz)).collect(),
                    ],
                )),
                _ => None,
            })
            .collect();
        let first_book = *books.keys().next().expect("a book");
        let (mut full, mut fast, mut exact_time) = (0, 0, 0);
        for f in frames.iter().filter(|f| f["channel"] == "l2Book") {
            let t = f["data"]["time"].as_u64().expect("time");
            if t < first_book {
                continue; // the l2Book snapshot sent on subscribe can predate the l2 snapshot
            }
            let (at, ours) = books
                .range(..=t)
                .next_back()
                .expect("book at or before the frame");
            exact_time += usize::from(*at == t);
            let theirs = wire_levels(&f["data"]["levels"]);
            let is_fast = f["data"]["fast"] == true;
            for side in 0..2 {
                assert!(ours[side].len() <= 20);
                if is_fast {
                    let n = theirs[side].len();
                    assert_eq!(
                        &ours[side][..n.min(ours[side].len())],
                        &theirs[side][..],
                        "{path:?} fast frame at {t}"
                    );
                } else {
                    assert_eq!(ours[side], theirs[side], "{path:?} l2Book frame at {t}");
                }
            }
            if is_fast { fast += 1 } else { full += 1 }
        }
        assert!(
            full >= 10,
            "{path:?}: only {full} default l2Book frames compared"
        );
        assert!(
            fast >= 300,
            "{path:?}: only {fast} fast l2Book frames compared"
        );
        assert!(
            exact_time > 300,
            "{path:?}: only {exact_time} frames had a Book at the same time"
        );
        // The core ran the same comparison itself.
        assert_eq!(stats.verifications_failed, 0);
        assert_eq!(stats.book_resyncs, 0);
        assert!(
            stats.verifications_ok as usize >= full + fast - 2,
            "{path:?}: {stats:?}"
        );
    }
}

#[test]
fn compressed_and_plain_diffs_both_apply() {
    let (mut plain, mut compressed) = (0, 0);
    for path in fixtures() {
        for f in frames(&path).iter().filter(|f| f["channel"] == "l2") {
            plain += usize::from(f["data"].get("u").is_some());
            compressed += usize::from(f["data"].get("c").is_some());
        }
        let (_, stats, _) = replay_all(&path);
        assert_eq!(
            stats.book_resyncs + stats.diffs_while_awaiting + stats.stale_diffs_dropped,
            0
        );
    }
    assert!(
        plain > 100 && compressed > 100,
        "plain {plain}, compressed {compressed}"
    );
}

/// Rewrites the `n`-th `l2` diff of a recording with `edit` and returns the new text. `edit`
/// always sees the plain form `{"u": diff}`; a compressed diff is decoded first.
fn corrupt(path: &PathBuf, n: usize, edit: impl Fn(&mut Value)) -> String {
    let mut seen = 0;
    let mut out = String::new();
    for line in std::fs::read_to_string(path).expect("fixture").lines() {
        let mut v: Value = serde_json::from_str(line).expect("json");
        if v["msg"]["channel"] == "l2" && v["msg"]["data"].get("s").is_none() {
            seen += 1;
            if seen == n {
                let data = &mut v["msg"]["data"];
                if let Some(c) = data.get("c").and_then(|c| c.as_str()) {
                    let diff: Value = sb_types::compress::decode(c).expect("fixture diff decodes");
                    *data = serde_json::json!({ "u": diff });
                }
                edit(data);
            }
        }
        out.push_str(&v.to_string());
        out.push('\n');
    }
    assert!(seen >= n, "only {seen} diffs");
    out
}

fn run(
    text: String,
) -> (
    Vec<MarketEvent>,
    sb_feed::core::CoreStats,
    Vec<(u64, Signal)>,
) {
    let mut replay = Replay::from_reader(Cursor::new(text), CoreConfig::default());
    let mut events = Vec::new();
    for item in replay.by_ref() {
        events.push(item.expect("line parses"));
    }
    (events, replay.stats().clone(), replay.signals().to_vec())
}

fn assert_resynced(
    events: &[MarketEvent],
    stats: &sb_feed::core::CoreStats,
    signals: &[(u64, Signal)],
    coin: &str,
) {
    assert_ordered(events);
    assert!(stats.book_resyncs >= 1);
    assert!(
        signals
            .iter()
            .any(|(_, s)| matches!(s, Signal::ResyncBook { coin: c, .. } if c == coin)),
        "no resync signal: {signals:?}"
    );
    let gap = events
        .iter()
        .position(|e| matches!(e, MarketEvent::Gap { coin: Some(c), .. } if c == coin))
        .expect("a Gap for the coin");
    // No book is emitted between the Gap and the next full snapshot, and books do resume.
    let after: Vec<&MarketEvent> = events[gap..]
        .iter()
        .filter(|e| matches!(e, MarketEvent::Book { .. }))
        .collect();
    assert!(
        after.len() > 100,
        "books did not resume after the gap ({} books)",
        after.len()
    );
    let MarketEvent::Book { bids, asks, .. } = after[0] else {
        unreachable!()
    };
    assert_eq!((bids.len(), asks.len()), (20, 20));
    assert!(
        bids.iter().all(|l| l.n > 0),
        "the first book after a resync is a full snapshot with order counts"
    );
    // After the resync the book is verified against l2Book frames again.
    assert!(stats.verifications_ok > 100);
}

#[test]
fn out_of_range_removal_triggers_resync_and_gap() {
    let path = fixtures()
        .into_iter()
        .find(|p| p.ends_with("BTC.all.jsonl"))
        .expect("BTC");
    let text = corrupt(&path, 5, |data| {
        data["u"]["r"] = serde_json::json!([[57], []])
    });
    let (events, stats, signals) = run(text);
    assert_resynced(&events, &stats, &signals, "BTC");
    let reason = events
        .iter()
        .find_map(|e| match e {
            MarketEvent::Gap { reason, .. } => Some(reason.clone()),
            _ => None,
        })
        .expect("gap");
    assert!(reason.contains("did not apply"), "{reason}");
}

#[test]
fn silently_wrong_diff_is_caught_by_l2book_verification() {
    // A diff that applies cleanly but leaves the wrong size: only the comparison with the full
    // l2Book frames can notice.
    let path = fixtures()
        .into_iter()
        .find(|p| p.ends_with("ETH.all.jsonl"))
        .expect("ETH");
    let text = corrupt(&path, 3, |data| {
        let level = &mut data["u"]["l"];
        // Resize whatever the diff touched first (or add a far bid if it touched nothing).
        if let Some(first) = level[0].as_array_mut().and_then(|a| a.first_mut()) {
            first["s"] = serde_json::json!("123456.7");
        } else {
            level[0] = serde_json::json!([{"p": "1.0", "s": "123456.7"}]);
        }
    });
    let (events, stats, signals) = run(text);
    assert!(stats.verifications_failed >= 1 || stats.book_resyncs >= 1);
    assert_resynced(&events, &stats, &signals, "ETH");
}

#[test]
fn undecodable_compressed_diff_triggers_resync_and_gap() {
    let path = fixtures()
        .into_iter()
        .find(|p| p.ends_with("ENA.all.jsonl"))
        .expect("ENA");
    let text = corrupt(&path, 4, |data| {
        *data = serde_json::json!({"c": "bm90IGRlZmxhdGU="})
    });
    let (events, stats, signals) = run(text);
    assert_resynced(&events, &stats, &signals, "ENA");
}

#[test]
fn clock_fills_silences() {
    // XYZ100 is the quietest recording; with a 100 ms clock no two events are far apart in
    // local time, and clock times never run ahead of later events.
    let path = fixtures()
        .into_iter()
        .find(|p| p.ends_with("xyz_XYZ100.all.jsonl"))
        .expect("XYZ100");
    let cfg = CoreConfig {
        clock_interval_ms: 100,
        ..CoreConfig::default()
    };
    let mut replay = Replay::open(&path, cfg).expect("open");
    let (mut last_at, mut max_gap, mut clocks, mut events) = (None, 0u64, 0, Vec::new());
    while let Some(item) = replay.next_timed() {
        let (at, e) = item.expect("clean");
        if let Some(prev) = last_at {
            max_gap = max_gap.max(at - prev);
        }
        last_at = Some(at);
        clocks += usize::from(matches!(e, MarketEvent::Clock { .. }));
        events.push(e);
    }
    assert!(clocks > 50, "{clocks} clock events");
    // A Clock needs time to have provably passed: lag (~0.4 s) + margin (0.6 s) + hold + interval.
    assert!(max_gap <= 1500, "{max_gap} ms without any event");
    assert_ordered(&events);
    assert_eq!(replay.stats().clock_retimed, 0);
}

#[test]
fn replay_fills_the_cache() {
    let path = fixtures()
        .into_iter()
        .find(|p| p.ends_with("BTC.all.jsonl"))
        .expect("BTC");
    let mut replay = Replay::open(&path, CoreConfig::default()).expect("open");
    let events: Vec<MarketEvent> = replay.by_ref().map(|e| e.expect("clean")).collect();
    let cache = replay.cache();
    let book = cache.book("BTC").expect("book cached");
    let last_book = events
        .iter()
        .rev()
        .find(|e| matches!(e, MarketEvent::Book { .. }))
        .expect("book event");
    assert_eq!(book.time, last_book.time_ms());
    assert_eq!((book.levels[0].len(), book.levels[1].len()), (20, 20));
    assert!(cache.bbo("BTC").is_some());
    assert!(cache.mid("BTC").is_some());
    let trades = cache.recent_trades("BTC");
    assert_eq!(trades.len(), 200);
    assert!(trades.windows(2).all(|w| w[0].time <= w[1].time));
    assert!(cache.coin("BTC").expect("entry").l2_book_frame.is_some());
    assert_eq!(cache.coins(), vec!["BTC".to_string()]);
}

#[tokio::test(start_paused = true)]
async fn paced_replay_yields_the_same_events() {
    let path = fixtures()
        .into_iter()
        .find(|p| p.ends_with("ENA.all.jsonl"))
        .expect("ENA");
    let (expected, _, _) = replay_all(&path);
    for pace in [Pace::AsFast, Pace::Recorded { speed: 50.0 }] {
        let started = tokio::time::Instant::now();
        let (mut rx, _cache) = spawn_replay(&path, CoreConfig::default(), pace).expect("spawn");
        let mut got = Vec::new();
        while let Some(e) = rx.recv().await {
            got.push(e);
        }
        assert_eq!(got, expected);
        let elapsed = started.elapsed().as_secs_f64();
        match pace {
            Pace::AsFast => assert!(elapsed < 1.0),
            // 189.8 s of recording at 50x.
            Pace::Recorded { .. } => assert!((3.5..4.2).contains(&elapsed), "took {elapsed} s"),
        }
    }
}

/// The bundled order-level capture: one minute of BTC built from the public "An Open Book"
/// dataset (tools/l4/convert_open_book.py), in `order_book_server`'s `l4Book` format.
#[test]
fn l4_capture_replays_into_orders_trades_and_an_uncrossed_book() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/l4/BTC.l4.jsonl.gz");
    let mut replay = Replay::open(&path, CoreConfig::default()).expect("open");
    let events: Vec<MarketEvent> = replay.by_ref().map(|e| e.expect("event")).collect();
    let count = |f: fn(&MarketEvent) -> bool| events.iter().filter(|e| f(e)).count();
    assert_eq!(count(|e| matches!(e, MarketEvent::OrderBook { .. })), 1);
    assert!(
        matches!(events[0], MarketEvent::OrderBook { .. }),
        "the snapshot comes first"
    );
    assert_eq!(count(|e| matches!(e, MarketEvent::Gap { .. })), 0);
    let diffs: usize = events
        .iter()
        .map(|e| match e {
            MarketEvent::OrderDiffs { diffs, .. } => diffs.len(),
            _ => 0,
        })
        .sum();
    assert!(diffs > 70_000, "{diffs} order changes");
    assert!(count(|e| matches!(e, MarketEvent::Trade { .. })) > 100);
    // Keeping the order-level book from the events gives the aggregate the feed emitted.
    let mut book = sb_core::L4Book::default();
    let mut books = 0;
    for e in &events {
        match e {
            MarketEvent::OrderBook { bids, asks, .. } => {
                book = sb_core::L4Book::from_orders(bids, asks)
            }
            MarketEvent::OrderDiffs { diffs, .. } => {
                for d in diffs {
                    book.apply(d);
                }
            }
            MarketEvent::Book { bids, asks, .. } => {
                books += 1;
                assert_eq!(bids, &book.levels(sb_core::Side::Bid, 20));
                assert_eq!(asks, &book.levels(sb_core::Side::Ask, 20));
                if let (Some(b), Some(a)) = (bids.first(), asks.first()) {
                    assert!(b.px < a.px, "crossed book: {} / {}", b.px, a.px);
                }
            }
            _ => {}
        }
    }
    assert!(books > 500);
    assert_ordered(&events);
    let unknown = replay.stats().l4_unknown_orders;
    assert!(
        (unknown as f64) < diffs as f64 * 0.05,
        "{unknown} changes to orders older than the snapshot"
    );
}
