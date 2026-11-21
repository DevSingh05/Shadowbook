//! A scripted in-process session: record it, replay it, seek in it, break it.

use std::path::{Path, PathBuf};

use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use sb_core::{AssetMeta, Level, MarginTier, MarketEvent, Side};
use sb_engine::{
    Command, Effect, Engine, EngineConfig, Grouping, OrderKind, OrderRequest, Submission, Tif,
};
use sb_recorder::{
    AnnotationKind, AnnotationRequest, Entry, Input, Recorder, RecorderConfig, Session,
};
use serde_json::json;

const A: &str = "0x00000000000000000000000000000000000000aa";
const B: &str = "0x00000000000000000000000000000000000000bb";
const C: &str = "0x00000000000000000000000000000000000000cc";
const T0: u64 = 1_795_215_000_000;

fn scratch(name: &str) -> PathBuf {
    // A fresh directory per run under target/, so nothing has to be cleaned up first.
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("sb-recorder")
        .join(format!("{name}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn btc() -> AssetMeta {
    AssetMeta {
        coin: "BTC".into(),
        asset_id: 0,
        sz_decimals: 5,
        max_leverage: 40,
        margin_tiers: vec![MarginTier {
            lower_bound: dec!(0),
            max_leverage: 40,
        }],
        only_isolated: false,
        is_delisted: false,
    }
}

fn levels(side: &[(Decimal, Decimal)]) -> Vec<Level> {
    side.iter()
        .map(|(px, sz)| Level {
            px: *px,
            sz: *sz,
            n: 1,
        })
        .collect()
}

fn book(t: u64, shift: Decimal) -> MarketEvent {
    MarketEvent::Book {
        coin: "BTC".into(),
        time_ms: t,
        bids: levels(&[(dec!(59118) + shift, dec!(1.0)), (dec!(59100), dec!(0.2))]),
        asks: levels(&[(dec!(59119) + shift, dec!(0.5)), (dec!(59121), dec!(2.0))]),
    }
}

fn trade(t: u64, px: Decimal, sz: Decimal) -> MarketEvent {
    MarketEvent::Trade {
        coin: "BTC".into(),
        time_ms: t,
        px,
        sz,
        aggressor: Side::Ask,
        tid: t,
        hash: format!("0xfeed{t:060x}"),
    }
}

fn order(side: Side, px: Decimal, sz: Decimal, tif: Tif, cloid: Option<&str>) -> Command {
    Command::Order {
        orders: vec![OrderRequest {
            coin: "BTC".into(),
            side,
            limit_px: px,
            sz,
            reduce_only: false,
            kind: OrderKind::Limit { tif },
            cloid: cloid.map(str::to_string),
        }],
        grouping: Grouping::Na,
        builder: None,
    }
}

struct Script {
    engine: Engine,
    rec: Recorder,
    req: u64,
    /// `(step, time, serialized engine)` sampled along the way, for the seek checks. Samples are
    /// taken before time moves on, so the state at their time is the sampled one.
    samples: Vec<(u64, u64, String)>,
}

impl Script {
    fn input(&mut self, input: Input) -> Vec<Effect> {
        self.rec.apply(&mut self.engine, input).unwrap()
    }

    fn ev(&mut self, ev: MarketEvent) -> Vec<Effect> {
        self.input(Input::Event(ev))
    }

    fn sub(&mut self, account: &str, apply_at: u64, command: Command) -> Submission {
        self.req += 1;
        Submission {
            request_id: self.req,
            account: account.into(),
            apply_at,
            command,
            tx_hash: None,
        }
    }

    fn execute(&mut self, account: &str, command: Command) -> Vec<Effect> {
        let s = self.sub(account, self.engine.now(), command);
        self.input(Input::Execute(s))
    }

    fn submit(&mut self, account: &str, command: Command) {
        let s = self.sub(account, self.engine.now() + 200, command);
        self.input(Input::Submit(s));
    }

    fn sample(&mut self) {
        let t = self.engine.now();
        self.samples.push((
            self.rec.steps(),
            t,
            serde_json::to_string(&self.engine).unwrap(),
        ));
    }

    fn note(&mut self, user: &str, kind: AnnotationKind, cloid: Option<&str>) -> String {
        let req = AnnotationRequest {
            user: user.to_string(),
            time: None,
            kind,
            text: format!("{kind:?} by {user}"),
            data: json!({"signal": 0.7, "inputs": [1, 2, 3]}),
            tags: vec!["test".into()],
            cloid: cloid.map(str::to_string),
            decision_id: Some("d1".into()),
        };
        self.rec.annotate(req, &self.engine).unwrap().id
    }
}

/// Records a session with every kind of input, checkpoints every 5 s of exchange time and
/// segments of 64 KiB. Returns the session directory and the samples.
fn record(name: &str) -> (PathBuf, Vec<(u64, u64, String)>, Engine) {
    let dir = scratch(name);
    let cfg = RecorderConfig {
        segment_bytes: 64 * 1024,
        checkpoint_every_ms: 5_000,
        checkpoint_every_steps: 1_000_000,
        ..RecorderConfig::new(&dir)
    };
    let engine = Engine::new(EngineConfig::default());
    let rec = Recorder::create(cfg, &engine, T0).unwrap();
    let mut s = Script {
        engine,
        rec,
        req: 0,
        samples: Vec::new(),
    };
    s.ev(MarketEvent::Meta {
        time_ms: T0,
        assets: vec![btc()],
    });
    s.ev(book(T0 + 100, dec!(0)));
    s.execute(
        A,
        Command::CreateAccount {
            balance: Some(dec!(10000)),
        },
    );
    s.execute(B, Command::CreateAccount { balance: None });

    // A note with no cloid links to A's next order; one with a cloid to the order carrying it.
    let next = s.note(A, AnnotationKind::Decision, None);
    let by_cloid = s.note(
        A,
        AnnotationKind::Prompt,
        Some("0x000000000000000000000000000000c1"),
    );
    s.submit(A, order(Side::Bid, dec!(62074), dec!(0.01), Tif::Ioc, None));
    s.sample();
    let mut t = T0 + 500;
    for i in 0..200u64 {
        let shift = Decimal::from(i % 5);
        s.ev(book(t, shift));
        if i % 7 == 3 {
            s.ev(trade(t + 10, dec!(59100), dec!(0.05)));
        }
        if i == 20 {
            s.submit(
                A,
                order(
                    Side::Bid,
                    dec!(59100),
                    dec!(0.01),
                    Tif::Gtc,
                    Some("0x000000000000000000000000000000C1"),
                ),
            );
        }
        if i == 60 {
            s.input(Input::SetMark {
                coin: "BTC".into(),
                mark_px: dec!(59000),
            });
        }
        if i == 90 {
            s.submit(B, order(Side::Ask, dec!(56163), dec!(0.02), Tif::Ioc, None));
        }
        if i == 120 {
            s.input(Input::ResetAccount {
                address: B.into(),
                balance: Some(dec!(500)),
            });
        }
        if i == 150 {
            s.input(Input::MoveAccount {
                from: B.into(),
                to: C.into(),
            });
        }
        if i % 40 == 39 {
            s.sample();
        }
        t += 250;
    }
    s.ev(MarketEvent::Clock { time_ms: t + 1000 });
    s.sample();
    let final_engine = s.engine.clone();
    let meta = s.rec.finish(&s.engine).unwrap();
    assert!(meta.closed);
    assert_eq!(meta.annotations, 2);
    // Keep the ids for the annotation test.
    std::fs::write(dir.join("ids.txt"), format!("{next}\n{by_cloid}\n")).unwrap();
    let session = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.is_dir())
        .unwrap();
    (session, s.samples, final_engine)
}

#[test]
fn a_recorded_session_replays_to_the_identical_state() {
    let (dir, _, final_engine) = record("replay");
    let session = Session::open(&dir).unwrap();
    assert!(session.is_closed());
    assert!(session.warnings().is_empty(), "{:?}", session.warnings());
    assert!(
        dir.join("000001.jsonl").is_file(),
        "64 KiB segments: the session must have rotated"
    );
    let report = session.replay().unwrap();
    assert!(report.ok(), "{report:?}");
    assert!(report.final_state_matched);
    assert!(report.checkpoints_checked >= 5, "{report:?}");
    assert_eq!(report.steps, session.steps());
    // The final state read back equals the live engine's, byte for byte.
    let last = session.engine_at(u64::MAX).unwrap();
    assert_eq!(
        serde_json::to_string(&last).unwrap(),
        serde_json::to_string(&final_engine).unwrap()
    );
    // The derived outputs are there to read without replaying.
    let fills: usize = session
        .steps_iter()
        .map(|s| s.unwrap())
        .map(|s| {
            s.effects
                .iter()
                .filter(|e| matches!(e, Effect::Fill { .. }))
                .count()
        })
        .sum();
    assert!(fills >= 2, "the IOC orders filled");
}

#[test]
fn seeking_gives_the_state_at_each_moment() {
    let (dir, samples, _) = record("seek");
    let session = Session::open(&dir).unwrap();
    assert!(session.checkpoints().len() > 3);
    for (seq, t, expected) in &samples {
        let engine = session.engine_at(*t).unwrap();
        assert_eq!(&serde_json::to_string(&engine).unwrap(), expected, "at {t}");
        let engine = session.engine_after_step(*seq).unwrap();
        assert_eq!(
            &serde_json::to_string(&engine).unwrap(),
            expected,
            "after {seq}"
        );
    }
    // Before the first step: the starting state.
    let start = session.engine_at(0).unwrap();
    assert_eq!(start.now(), 0);
    assert!(start.account_addresses().is_empty());

    // The telemetry view.
    let (_, t, _) = samples[2];
    let state = session.state_at(t).unwrap();
    let a = state.account(A).expect("A exists");
    let ch = state.engine.clearinghouse_state(A);
    assert_eq!(a.equity, ch.margin_summary.account_value);
    assert_eq!(a.cash, ch.margin_summary.total_raw_usd);
    assert_eq!(a.positions.len(), 1, "A holds the IOC buy");
    assert_eq!(a.open_orders, state.engine.open_orders(A));
    assert!(!state.recent_fills(A, 10).is_empty());
    let book = state.book("BTC").expect("book");
    assert_eq!(book.bids.len(), 2);
    assert!(book.mid.is_some());
    assert_eq!(state.accounts().len(), 2);
    assert_eq!(state.annotations_of(A).len(), 2);
    // Account C exists only after the move.
    let end = session.state_at(u64::MAX).unwrap();
    assert!(end.account(C).is_some() && end.account(B).is_none());

    // Steps in a window come in order and inside it.
    let (from, to) = (samples[1].1, samples[3].1);
    let mut last = from;
    let mut n = 0;
    for s in session.steps_between(from, to) {
        let s = s.unwrap();
        assert!(s.time_ms >= last && s.time_ms <= to);
        last = s.time_ms;
        n += 1;
    }
    assert!(n > 10);
}

#[test]
fn annotations_round_trip_and_link_to_orders() {
    let (dir, _, final_engine) = record("annotate");
    let ids = std::fs::read_to_string(dir.parent().unwrap().join("ids.txt")).unwrap();
    let ids: Vec<&str> = ids.lines().collect();
    let session = Session::open(&dir).unwrap();
    let notes = session.annotations();
    assert_eq!(notes.len(), 2);
    let next = notes.iter().find(|a| a.id == ids[0]).unwrap();
    assert_eq!(next.kind, AnnotationKind::Decision);
    assert_eq!(next.user, A);
    assert_eq!(next.account.as_deref(), Some(A));
    assert_eq!(next.time_ms, T0 + 100);
    assert_eq!(next.data, json!({"signal": 0.7, "inputs": [1, 2, 3]}));
    assert_eq!(next.tags, vec!["test".to_string()]);
    assert_eq!(next.decision_id.as_deref(), Some("d1"));
    // Linked to A's first order: the IOC buy.
    assert_eq!(next.linked_oids.len(), 1);
    let ioc = final_engine
        .order_status(A, &sb_engine::OrderRef::Oid(next.linked_oids[0]))
        .expect("linked order exists");
    assert_eq!(ioc.tif, Tif::Ioc);
    // The cloid note skipped the IOC and waited for the order with its cloid (case-insensitive).
    let by_cloid = notes.iter().find(|a| a.id == ids[1]).unwrap();
    assert_eq!(by_cloid.linked_oids.len(), 1);
    let gtc = final_engine
        .order_status(A, &sb_engine::OrderRef::Oid(by_cloid.linked_oids[0]))
        .expect("linked order exists");
    assert_eq!(gtc.tif, Tif::Gtc);
    // Annotations appear in the entry stream too.
    let in_stream = session
        .entries()
        .filter(|e| matches!(e, Ok(Entry::Annotation(_))))
        .count();
    assert_eq!(in_stream, 2);
}

fn last_segment(dir: &Path) -> PathBuf {
    let mut n = 0;
    while dir.join(sb_recorder::segment_name(n + 1)).is_file() {
        n += 1;
    }
    dir.join(sb_recorder::segment_name(n))
}

#[test]
fn a_truncated_last_record_is_ignored_with_a_warning() {
    let (dir, samples, _) = record("crash");
    let path = last_segment(&dir);
    let bytes = std::fs::read(&path).unwrap();
    // Cut the end record in half, as a crash mid-write would.
    let cut = bytes.len() - 2000;
    std::fs::write(&path, &bytes[..cut]).unwrap();
    let session = Session::open(&dir).unwrap();
    assert!(!session.is_closed());
    assert_eq!(session.warnings().len(), 1, "{:?}", session.warnings());
    assert!(session.warnings()[0].contains("truncated"));
    let report = session.replay().unwrap();
    assert!(report.ok(), "{report:?}");
    assert!(!report.final_state_matched);
    let (_, t, expected) = samples.last().unwrap();
    assert_eq!(
        &serde_json::to_string(&session.engine_at(*t).unwrap()).unwrap(),
        expected
    );

    // A torn step line (no newline) after a crash while recording.
    let mut torn = std::fs::read(&path).unwrap();
    let start = torn.iter().rposition(|b| *b == b'\n').unwrap() + 1;
    torn.truncate(start);
    torn.extend_from_slice(br#"{"k":"step","seq":99999,"time_ms":1,"input":{"ev"#);
    std::fs::write(&path, &torn).unwrap();
    let session = Session::open(&dir).unwrap();
    assert_eq!(session.warnings().len(), 1);
    assert!(session.replay().unwrap().ok());

    // Damage that is not at the end is an error, not a warning.
    let first = dir.join(sb_recorder::segment_name(0));
    let mut bytes = std::fs::read(&first).unwrap();
    let mid = bytes.len() / 2;
    let line_start = bytes[..mid].iter().rposition(|b| *b == b'\n').unwrap() + 1;
    bytes[line_start] = b'#';
    std::fs::write(&first, &bytes).unwrap();
    assert!(Session::open(&dir).is_err());
}

#[test]
fn a_tampered_recording_reports_the_first_divergence() {
    // A changed input: the state after it differs, and the next checkpoint says where.
    let (dir, _, _) = record("diverge-state");
    let path = dir.join(sb_recorder::segment_name(0));
    let text = std::fs::read_to_string(&path).unwrap();
    let tampered = text.replacen("\"balance\":\"10000\"", "\"balance\":\"10001\"", 1);
    assert_ne!(tampered, text);
    std::fs::write(&path, tampered).unwrap();
    let report = Session::open(&dir).unwrap().replay().unwrap();
    let d = report.divergence.expect("diverges");
    assert_eq!(d.what, "checkpoint");
    assert!(
        d.detail.starts_with(&format!("$engine.accounts.{A}.cash")),
        "{d:?}"
    );

    // Changed recorded effects: the replay names the exact step.
    let (dir, _, _) = record("diverge-effects");
    let path = dir.join(sb_recorder::segment_name(0));
    let text = std::fs::read_to_string(&path).unwrap();
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    let (i, seq) = lines
        .iter()
        .enumerate()
        .find_map(|(i, l)| {
            let v: serde_json::Value = serde_json::from_str(l).unwrap();
            let fills = v["effects"]
                .as_array()
                .is_some_and(|fx| fx.iter().any(|e| e.get("Fill").is_some()));
            fills.then(|| (i, v["seq"].as_u64().unwrap()))
        })
        .expect("a step with a fill");
    let mut v: serde_json::Value = serde_json::from_str(&lines[i]).unwrap();
    v["effects"].as_array_mut().unwrap().pop();
    lines[i] = v.to_string();
    std::fs::write(&path, lines.join("\n") + "\n").unwrap();
    let report = Session::open(&dir).unwrap().replay().unwrap();
    let d = report.divergence.expect("diverges");
    assert_eq!((d.what.as_str(), d.seq), ("effects", seq), "{d:?}");
    assert!(d.detail.contains("items"), "{d:?}");
}

/// A note without a cloid explains the account's *next* order request. An order that was
/// already in flight when the note was taken (submitted before it, landing after it because of
/// the modelled latency) must not take the link.
#[test]
fn a_note_without_cloid_skips_an_order_already_in_flight() {
    let dir = scratch("in-flight");
    let engine = Engine::new(EngineConfig::default());
    let rec = Recorder::create(RecorderConfig::new(&dir), &engine, T0).unwrap();
    let mut s = Script {
        engine,
        rec,
        req: 0,
        samples: Vec::new(),
    };
    s.ev(MarketEvent::Meta {
        time_ms: T0,
        assets: vec![btc()],
    });
    s.ev(book(T0 + 100, dec!(0)));
    s.execute(A, Command::CreateAccount { balance: None });

    // Sent before the note, lands after it.
    s.submit(A, order(Side::Bid, dec!(59000), dec!(0.01), Tif::Gtc, None));
    let note = s.note(A, AnnotationKind::Decision, None);
    let fx = s.ev(book(T0 + 400, dec!(0)));
    let in_flight = resting_oid(&fx).expect("the first order rests");

    // The order the note was about.
    s.submit(A, order(Side::Bid, dec!(58900), dec!(0.01), Tif::Gtc, None));
    let fx = s.ev(book(T0 + 700, dec!(0)));
    let next = resting_oid(&fx).expect("the second order rests");
    assert_ne!(in_flight, next);
    s.rec.finish(&s.engine).unwrap();

    let session = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.is_dir())
        .unwrap();
    let session = Session::open(session).unwrap();
    let a = session.annotations().iter().find(|a| a.id == note).unwrap();
    assert_eq!(a.linked_oids, vec![next]);
}

fn resting_oid(fx: &[Effect]) -> Option<u64> {
    fx.iter().find_map(|e| match e {
        Effect::CommandResult {
            outcome: sb_engine::CommandOutcome::Order(statuses),
            ..
        } => statuses.iter().find_map(|st| match st {
            sb_engine::PlaceStatus::Resting { oid, .. } => Some(*oid),
            _ => None,
        }),
        _ => None,
    })
}

/// A bot that places an order first and then explains it, naming the order's cloid, gets its
/// note linked to that order (it used to wait for a later order with the same cloid forever).
#[test]
fn a_cloid_note_after_its_order_links_to_it() {
    let dir = scratch("cloid-after");
    let engine = Engine::new(EngineConfig::default());
    let rec = Recorder::create(RecorderConfig::new(&dir), &engine, T0).unwrap();
    let mut s = Script {
        engine,
        rec,
        req: 0,
        samples: Vec::new(),
    };
    s.ev(MarketEvent::Meta {
        time_ms: T0,
        assets: vec![btc()],
    });
    s.ev(book(T0 + 100, dec!(0)));
    s.execute(A, Command::CreateAccount { balance: None });
    let cloid = "0x000000000000000000000000000000D7";
    s.submit(
        A,
        order(Side::Bid, dec!(59000), dec!(0.01), Tif::Gtc, Some(cloid)),
    );
    let fx = s.ev(book(T0 + 400, dec!(0)));
    let oid = resting_oid(&fx).expect("the order rests");

    let req = AnnotationRequest {
        user: A.to_string(),
        time: None,
        kind: AnnotationKind::Decision,
        text: "why I bid".into(),
        data: json!(null),
        tags: vec![],
        cloid: Some(cloid.to_ascii_lowercase()),
        decision_id: None,
    };
    let stored = s.rec.annotate(req, &s.engine).unwrap();
    assert_eq!(stored.linked_oids, vec![oid], "the answer names the order");
    // A later order without a cloid does not take the note.
    s.submit(A, order(Side::Bid, dec!(58900), dec!(0.01), Tif::Gtc, None));
    s.ev(book(T0 + 700, dec!(0)));
    s.rec.finish(&s.engine).unwrap();

    let session = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.is_dir())
        .unwrap();
    let session = Session::open(session).unwrap();
    assert_eq!(session.annotations()[0].linked_oids, vec![oid]);
    assert!(session.replay().unwrap().ok());
}
