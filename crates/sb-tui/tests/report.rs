//! `shadowbook report` on the demo session.

use std::path::PathBuf;

use sb_tui::{Model, Report};

fn demo() -> Model {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/sessions/demo");
    Model::open(dir).expect("demo session opens")
}

#[test]
fn report_matches_the_demo_session() {
    let model = demo();
    let r = Report::of(&model, "demo");
    assert_eq!(r.accounts.len(), 2);
    let a = &r.accounts[0];
    assert!(a.account.starts_with("0x4d9b"), "busiest account first");
    assert_eq!(a.fills, 8);
    assert_eq!(a.coins, vec!["BTC".to_string()]);
    assert!((a.start_equity - 10_000.0).abs() < 1e-6);
    assert!((a.pnl - (a.end_equity - a.start_equity)).abs() < 1e-5);
    let end = model.equity_at(&a.account, model.end_ms).unwrap();
    assert!((a.end_equity - end).abs() < 1e-5);
    let shares = a.taker_pct + a.queue_pct + a.churn_pct + a.liquidation_pct;
    assert!((shares - 100.0).abs() < 1e-3);
    assert!(a.queue_pct > 0.0 && a.taker_pct > a.queue_pct);
    assert!(a.max_drawdown >= 0.0 && a.max_drawdown >= -a.pnl);
    let text = r.to_text();
    assert!(text.starts_with("session demo"));
    assert!(text.contains("queue~"), "{text}");
    assert!(text.contains("~ estimated"));
    let json = serde_json::to_value(&r).unwrap();
    assert_eq!(json["accounts"][0]["fills"], 8);
    assert!(json["accounts"][0]["winRatePct"].is_number());
}
