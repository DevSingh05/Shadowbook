//! Synthetic sessions start with a real BTC book but use only in-memory paper orders.
use rust_decimal::Decimal;
use sb_core::{MarketEvent, Side};
use sb_engine::{Command, Effect, Grouping, OrderKind, OrderRequest, Submission, Tif};
use sb_recorder::{Input, Recorder, RecorderConfig, Session};
use sb_tui::explain;
use std::path::Path;

#[test]
fn trace_distinguishes_rejection_cancellation_and_a_fill_before_cancel() {
    let tape = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/sessions/demo");
    let mut engine = Session::open(tape).unwrap().engine_after_step(3).unwrap();
    let now = engine.now();
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join("explain");
    let mut recorder = Recorder::create(RecorderConfig::new(root), &engine, now).unwrap();
    let dir = recorder.dir().to_owned();
    let mut id = 0;
    let mut sub = |at, command| {
        id += 1;
        Submission {
            request_id: id,
            account: "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            apply_at: at,
            command,
            tx_hash: None,
        }
    };
    let place = |limit_px| Command::Order {
        grouping: Grouping::Na,
        builder: None,
        orders: vec![OrderRequest {
            coin: "BTC".into(),
            side: Side::Bid,
            limit_px: Decimal::from(limit_px),
            sz: Decimal::new(1, 3),
            reduce_only: false,
            kind: OrderKind::Limit { tif: Tif::Alo },
            cloid: None,
        }],
    };
    let oid = |fx: Vec<Effect>| {
        fx.into_iter()
            .find_map(|e| match e {
                Effect::OrderUpdate { order } => Some(order.oid),
                _ => None,
            })
            .unwrap()
    };
    let cancel = |oid| Command::Cancel {
        cancels: vec![("BTC".into(), oid)],
    };
    let reject = oid(recorder
        .apply(&mut engine, Input::Execute(sub(now, place(60000_u32))))
        .unwrap());
    let canceled = oid(recorder
        .apply(&mut engine, Input::Execute(sub(now, place(59000))))
        .unwrap());
    recorder
        .apply(&mut engine, Input::Execute(sub(now, cancel(canceled))))
        .unwrap();
    let filled = oid(recorder
        .apply(&mut engine, Input::Execute(sub(now, place(59234))))
        .unwrap());
    recorder
        .apply(&mut engine, Input::Submit(sub(now + 500, cancel(filled))))
        .unwrap();
    recorder
        .apply(
            &mut engine,
            Input::Event(MarketEvent::Trade {
                coin: "BTC".into(),
                time_ms: now + 100,
                px: Decimal::from(59233),
                sz: Decimal::ONE,
                aggressor: Side::Ask,
                tid: 123,
                hash: "test".into(),
            }),
        )
        .unwrap();
    recorder
        .apply(
            &mut engine,
            Input::Event(MarketEvent::Clock { time_ms: now + 500 }),
        )
        .unwrap();
    recorder.finish(&engine).unwrap();
    let session = Session::open(dir).unwrap();
    assert!(session.replay().unwrap().ok());
    let text = |id| explain::order(&session, id).unwrap().unwrap().to_text();
    assert!(text(reject).contains("rejected"));
    assert!(text(canceled).contains("cancel   accepted"));
    let race = text(filled);
    assert!(race.find("cancel submitted").unwrap() < race.find("tid 123").unwrap());
    assert!(race.find("tid 123").unwrap() < race.find("already canceled, or filled").unwrap());
}
