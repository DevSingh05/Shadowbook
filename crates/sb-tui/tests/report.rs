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
    // 14 fills as userFills lists them; scope shows them as 8 rows (an order's pieces at one
    // moment merged).
    assert_eq!(a.fills, 14);
    assert_eq!(a.coins, vec!["BTC".to_string()]);
    assert!((a.start_equity - 10_000.0).abs() < 1e-6);
    assert!((a.pnl - (a.end_equity - a.start_equity)).abs() < 1e-5);
    let end = model.equity_at(&a.account, model.end_ms).unwrap();
    assert!((a.end_equity - end).abs() < 1e-5);
    let shares = a.taker_pct + a.queue_pct + a.churn_pct + a.liquidation_pct;
    assert!((shares - 100.0).abs() < 1e-3);
    assert!(a.queue_pct > 0.0 && a.taker_pct > a.queue_pct);
    assert!(a.max_drawdown >= 0.0 && a.max_drawdown >= -a.pnl);
    // Long 0.3 opened and closed in three orders, then short 0.2 opened and closed: two trips,
    // flat at the end, so the trips add up to realized PnL net of every fee.
    assert_eq!((a.trips, a.open_trips), (2, 0));
    assert_eq!((a.trip_wins, a.trip_losses), (1, 1));
    assert!((a.net_closed_pnl - (a.closed_pnl - a.fees)).abs() < 1e-6);
    let trips_net = a.avg_win.unwrap() + a.avg_loss.unwrap();
    assert!((trips_net - a.net_closed_pnl).abs() < 1e-5);
    assert_eq!(a.avg_hold_ms, Some(76_953.5), "(111.132 s + 42.775 s) / 2");
    assert_eq!(
        (a.sharpe, a.sortino),
        (None, None),
        "3 minutes: no hourly return"
    );
    let text = r.to_text();
    assert!(text.contains("sharpe    n/a (needs 2+ hours)"), "{text}");
    assert!(
        text.contains("round trips  2   won 1 lost 1 (50%)"),
        "{text}"
    );
    assert!(text.contains("fill win rate 83%"), "{text}");
    assert!(text.starts_with("session demo"));
    assert!(text.contains("queue~"), "{text}");
    assert!(text.contains("~ estimated"));
    let json = serde_json::to_value(&r).unwrap();
    assert_eq!(json["accounts"][0]["fills"], 14);
    assert!(json["accounts"][0]["winRatePct"].is_number());
    assert_eq!(json["accounts"][0]["trips"], 2);
    assert_eq!(json["accounts"][0]["tripWinRatePct"], 50.0);
    assert!(json["accounts"][0]["profitFactor"].is_number());
    assert!(json["accounts"][0]["sharpe"].is_null());
    assert!(json["accounts"][0]["sortino"].is_null());
    assert!(json["accounts"][1]["avgWin"].is_null(), "no winning trip");
}
