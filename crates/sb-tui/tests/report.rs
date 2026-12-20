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
    // Eleven of twelve closing pieces won. Scope combines them into
    // six closing rows, only five of which show a gain.
    assert_eq!(a.win_rate_pct, Some(91.6667));
    assert!(text.contains("fill win rate 92%"), "{text}");
    assert!(text.starts_with("session demo"));
    assert!(text.contains("queue~"), "{text}");
    assert!(text.contains("~ estimated"));
    let json = serde_json::to_value(&r).unwrap();
    assert_eq!(json["accounts"][0]["fills"], 14);
    assert_eq!(json["accounts"][0]["winRatePct"], 91.6667);
    assert_eq!(json["accounts"][0]["trips"], 2);
    assert_eq!(json["accounts"][0]["tripWinRatePct"], 50.0);
    assert!(json["accounts"][0]["profitFactor"].is_number());
    assert!(json["accounts"][0]["sharpe"].is_null());
    assert!(json["accounts"][0]["sortino"].is_null());
    assert!(json["accounts"][1]["avgWin"].is_null(), "no winning trip");
}

/// Copy a prefix of the demo to a new test log and append synthetic records
/// at the same millisecond. No exchange or stored account is touched.
fn with_tail(
    tag: &str,
    append: impl FnOnce(&mut std::fs::File, serde_json::Value, serde_json::Value),
) -> Model {
    use std::io::Write;
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "report-{}-{}-{}",
        tag,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir(&dir).unwrap();
    let mut out = std::fs::File::create_new(dir.join("000000.jsonl")).unwrap();
    let data = include_str!("../../../fixtures/sessions/demo/000000.jsonl");
    for line in data.lines() {
        let step: serde_json::Value = serde_json::from_str(line).unwrap();
        if !matches!(step["k"].as_str(), Some("header" | "checkpoint" | "step")) {
            continue;
        }
        writeln!(out, "{line}").unwrap();
        if let Some(effect) = step["effects"]
            .as_array()
            .and_then(|v| v.iter().find(|e| e.get("Fill").is_some()))
        {
            let fill = effect["Fill"].clone();
            append(&mut out, step, fill);
            drop(out);
            return Model::open(dir).unwrap();
        }
    }
    panic!("expected an opening fill");
}

#[test]
fn reset_clears_open_trips_even_without_another_fill() {
    use std::io::Write;
    let model = with_tail("reset", |out, step, fill| {
        writeln!(out, "{}", serde_json::json!({
            "k":"step", "seq":step["seq"].as_u64().unwrap()+1, "time_ms":step["time_ms"],
            "input":{"reset_account":{"address":fill["account"],"balance":"10000"}}, "effects":[]
        })).unwrap();
    });
    let r = Report::of(&model, "reset");
    assert_eq!(r.accounts[0].fills, 1);
    assert_eq!((r.accounts[0].trips, r.accounts[0].open_trips), (0, 0));
}

#[test]
fn mixed_closing_pieces_count_separately_even_at_one_timestamp() {
    use std::io::Write;
    let model = with_tail("pieces", |out, step, mut fill| {
        let pieces: Vec<_> = ["1", "-0.5", "0"]
            .into_iter()
            .enumerate()
            .map(|(i, pnl)| {
                let f = &mut fill["fill"];
                f["dir"] = "Close Long".into();
                f["side"] = "A".into();
                f["oid"] = 888.into();
                f["sz"] = "0.1".into();
                f["start_position"] = ["0.3", "0.2", "0.1"][i].into();
                f["closed_pnl"] = pnl.into();
                serde_json::json!({"Fill":fill})
            })
            .collect();
        writeln!(
            out,
            "{}",
            serde_json::json!({
                "k":"step", "seq":step["seq"].as_u64().unwrap()+1, "time_ms":step["time_ms"],
                "input":{"event":{"Clock":{"time_ms":step["time_ms"]}}}, "effects":pieces
            })
        )
        .unwrap();
    });
    assert_eq!(model.fills.last().unwrap().pieces, 3);
    let r = Report::of(&model, "pieces");
    assert_eq!(r.accounts[0].win_rate_pct, Some(33.3333));
}
