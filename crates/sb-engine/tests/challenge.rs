//! Prop-firm challenge rules (`sb_engine::challenge`). Every number is worked out by hand.
//!
//! The harness book: BTC asks 59119 (0.5), 59120, 59121; bids 59118 (1.0), 59117; mark 59119.
//! Buying 0.5 BTC at 59119 pays the base taker fee 0.5 × 59119 × 0.00045 = 13.301775, so the
//! challenge equity of a 10000 account holding it is `9986.698225 + 0.5 × (mark − 59119)`.

mod common;

use common::*;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use sb_core::Side;
use sb_engine::*;

const MS_PER_DAY: u64 = 86_400_000;
const DAILY_LOCK: &str = "Shadowbook: account locked: max daily loss of 500 USDC breached";

fn rules(daily: Option<Decimal>, drawdown: Option<Decimal>, target: Option<Decimal>) -> Command {
    Command::SetChallengeRules {
        rules: Some(ChallengeRules {
            max_daily_loss: daily,
            max_drawdown: drawdown,
            profit_target: target,
        }),
    }
}

/// A 10000 account with `rules`, long 0.5 BTC at 59119.
fn long_half(h: &mut H, command: Command) {
    h.open(A, dec!(10000));
    assert_eq!(h.cmd(A, command).0, CommandOutcome::Default);
    let (st, _) = h.place(A, limit(BTC, Side::Bid, dec!(59119), dec!(0.5), Tif::Ioc));
    assert!(matches!(st, PlaceStatus::Filled { .. }), "{st:?}");
    assert_eq!(h.e.challenge_equity(A), Some(dec!(9986.698225)));
}

fn breach(h: &H) -> Option<Breach> {
    h.e.challenge(A).and_then(|c| c.breach.clone())
}

fn order_error(h: &mut H, order: OrderRequest) -> CommandOutcome {
    h.cmd(
        A,
        Command::Order {
            orders: vec![order],
            grouping: Grouping::Na,
            builder: None,
        },
    )
    .0
}

#[test]
fn daily_loss_breach_cancels_closes_and_locks() {
    let mut h = H::new();
    long_half(&mut h, rules(Some(dec!(500)), None, None));
    let bid = h.resting(A, limit(BTC, Side::Bid, dec!(50000), dec!(0.001), Tif::Gtc));

    // Mark 58200: equity 9986.698225 − 459.5 = 9527.198225, a loss of 472.801775 ≤ 500.
    h.ev(ctx(BTC, 2000, dec!(58200), dec!(58200)));
    assert_eq!(breach(&h), None);

    // The book moves down; the mark has not yet, so nothing changes.
    h.ev(book(
        BTC,
        3000,
        &[(dec!(58099), dec!(1.0))],
        &[(dec!(58101), dec!(1.0))],
    ));
    assert_eq!(breach(&h), None);

    // Mark 58100: equity 9986.698225 − 509.5 = 9477.198225, a loss of 522.801775 > 500.
    let fx = h.ev(ctx(BTC, 4000, dec!(58100), dec!(58100)));
    let b = breach(&h).expect("breached");
    assert_eq!(b.rule, ChallengeRule::MaxDailyLoss);
    assert_eq!(b.limit, dec!(500));
    assert_eq!(b.loss, dec!(522.801775));
    assert_eq!(b.equity, dec!(9477.198225));
    assert_eq!(b.time_ms, 4000);
    assert!(fx.iter().any(|e| matches!(
        e,
        Effect::Warning {
            warning: Warning::ChallengeBreached {
                rule: ChallengeRule::MaxDailyLoss,
                ..
            },
            ..
        }
    )));

    // The resting bid is canceled and the position sold into the 58099 bid: realised
    // 0.5 × (58099 − 59119) = −510, fee 0.5 × 58099 × 0.00045 = 13.072275.
    assert_eq!(h.status(A, bid), OrderStatus::Canceled);
    let closes = fills_of(&fx);
    assert_eq!(closes.len(), 1);
    assert_eq!((closes[0].px, closes[0].sz), (dec!(58099), dec!(0.5)));
    assert_eq!(closes[0].fee, dec!(13.072275));
    assert!(h.e.open_orders(A).is_empty());
    let s = h.e.clearinghouse_state(A);
    assert!(s.asset_positions.is_empty());
    // 10000 − 510 − 13.301775 − 13.072275
    assert_eq!(s.margin_summary.account_value, dec!(9463.62595));

    // Locked: anything that adds risk is refused as a whole, reduce-only is not.
    let buy = limit(BTC, Side::Bid, dec!(58101), dec!(0.01), Tif::Ioc);
    assert_eq!(
        order_error(&mut h, buy.clone()),
        CommandOutcome::Error(DAILY_LOCK.into())
    );
    let mut reduce = buy.clone();
    reduce.reduce_only = true;
    assert_ne!(
        order_error(&mut h, reduce),
        CommandOutcome::Error(DAILY_LOCK.into())
    );

    // New rules start a new challenge and unlock; clearing them removes it.
    assert_eq!(
        h.cmd(A, rules(Some(dec!(500)), None, None)).0,
        CommandOutcome::Default
    );
    let c = h.e.challenge(A).expect("challenge");
    assert_eq!(c.breach, None);
    assert_eq!(c.start_equity, dec!(9463.62595));
    assert!(matches!(h.place(A, buy).0, PlaceStatus::Filled { .. }));
    let clear = Command::SetChallengeRules { rules: None };
    assert_eq!(h.cmd(A, clear).0, CommandOutcome::Default);
    assert_eq!(h.e.challenge(A), None);
}

#[test]
fn drawdown_runs_from_the_peak_and_the_target_is_marked() {
    let mut h = H::new();
    long_half(&mut h, rules(None, Some(dec!(300)), Some(dec!(200))));

    // Mark 59600: equity 9986.698225 + 240.5 = 10227.198225, profit 227.198225 ≥ 200.
    h.ev(ctx(BTC, 2000, dec!(59600), dec!(59600)));
    let c = h.e.challenge(A).unwrap();
    assert_eq!(c.target_reached_at, Some(2000));
    assert_eq!(c.peak_equity, dec!(10227.198225));

    // Mark 59020: equity 9937.198225, 290 below the peak: within 300.
    h.ev(ctx(BTC, 3000, dec!(59020), dec!(59020)));
    assert_eq!(breach(&h), None);
    // Mark 59000: 300 below the peak, not more: still fine.
    h.ev(ctx(BTC, 4000, dec!(59000), dec!(59000)));
    assert_eq!(breach(&h), None);
    // Mark 58999: 300.5 below.
    h.ev(ctx(BTC, 5000, dec!(58999), dec!(58999)));
    let b = breach(&h).expect("breached");
    assert_eq!(b.rule, ChallengeRule::MaxDrawdown);
    assert_eq!(b.loss, dec!(300.5));
    assert_eq!(b.equity, dec!(9926.698225));
    // The target stays marked.
    assert_eq!(h.e.challenge(A).unwrap().target_reached_at, Some(2000));
    assert_eq!(
        order_error(
            &mut h,
            limit(BTC, Side::Bid, dec!(59119), dec!(0.01), Tif::Ioc)
        ),
        CommandOutcome::Error(
            "Shadowbook: account locked: max drawdown of 300 USDC breached".into()
        )
    );
}

#[test]
fn the_daily_loss_restarts_each_utc_day() {
    let mut h = H::new();
    long_half(&mut h, rules(Some(dec!(500)), None, None));
    // Day 0, mark 58319: equity 9586.698225, 413.301775 below the day's 10000.
    h.ev(ctx(BTC, 2000, dec!(58319), dec!(58319)));
    assert_eq!(breach(&h), None);
    // Day 1 starts at 9586.698225.
    h.ev(ctx(BTC, MS_PER_DAY + 1000, dec!(58319), dec!(58319)));
    let c = h.e.challenge(A).unwrap();
    assert_eq!((c.day, c.day_start_equity), (1, dec!(9586.698225)));
    // Mark 57319: 500 below the day start exactly (913.3 below the challenge start): fine.
    h.ev(ctx(BTC, MS_PER_DAY + 2000, dec!(57319), dec!(57319)));
    assert_eq!(breach(&h), None);
    // Mark 57318: 500.5 below.
    h.ev(ctx(BTC, MS_PER_DAY + 3000, dec!(57318), dec!(57318)));
    assert_eq!(breach(&h).map(|b| b.loss), Some(dec!(500.5)));
}

#[test]
fn deposits_are_neither_profit_nor_loss() {
    let mut h = H::new();
    h.open(A, dec!(10000));
    assert_eq!(
        h.cmd(A, rules(Some(dec!(500)), None, Some(dec!(200)))).0,
        CommandOutcome::Default
    );
    // 1000 in: not profit.
    let fund = Command::Fund { amount: dec!(1000) };
    assert_eq!(h.cmd(A, fund).0, CommandOutcome::Default);
    let c = h.e.challenge(A).unwrap();
    assert_eq!(c.target_reached_at, None);
    assert_eq!(
        (c.start_equity, c.day_start_equity, c.peak_equity),
        (dec!(11000), dec!(11000), dec!(11000))
    );
    // 800 to a builder dex stays in the challenge equity: neither a loss nor a deposit.
    let xyz = Command::Transfer {
        from: Pool::Perp(String::new()),
        to: Pool::Perp("xyz".into()),
        token: TokenRef {
            name: "USDC".into(),
            index: 0,
        },
        amount: dec!(800),
    };
    assert_eq!(h.cmd(A, xyz).0, CommandOutcome::Default);
    assert_eq!(h.e.challenge_equity(A), Some(dec!(11000)));
    let c = h.e.challenge(A).unwrap();
    assert_eq!(c.breach, None);
    assert_eq!(c.day_start_equity, dec!(11000));
    // Moving it back is not a deposit either.
    let back = Command::Transfer {
        from: Pool::Perp("xyz".into()),
        to: Pool::Perp(String::new()),
        token: TokenRef {
            name: "USDC".into(),
            index: 0,
        },
        amount: dec!(800),
    };
    assert_eq!(h.cmd(A, back).0, CommandOutcome::Default);
    assert_eq!(h.e.challenge_equity(A), Some(dec!(11000)));
    // USDC moved to spot still counts.
    let spot = Command::Transfer {
        from: Pool::Perp(String::new()),
        to: Pool::Spot,
        token: TokenRef {
            name: "USDC".into(),
            index: 0,
        },
        amount: dec!(700),
    };
    assert_eq!(h.cmd(A, spot).0, CommandOutcome::Default);
    assert_eq!(h.e.challenge_equity(A), Some(dec!(11000)));
    assert_eq!(h.e.challenge(A).unwrap().day_start_equity, dec!(11000));
}

/// A loss on a builder (HIP-3) dex counts against the rules. Before, the challenge equity left
/// builder-dex balances out, so USDC moved to `xyz` could be lost there without a breach.
#[test]
fn a_builder_dex_loss_breaches() {
    const XYZ: &str = "xyz:XYZ100";
    let mut h = H::new();
    h.ev(book(
        XYZ,
        1000,
        &[(dec!(25366), dec!(10))],
        &[(dec!(25375), dec!(10))],
    ));
    h.ev(ctx(XYZ, 1000, dec!(25370), dec!(25370)));
    h.open(A, dec!(10000));
    assert_eq!(
        h.cmd(A, rules(None, Some(dec!(100)), None)).0,
        CommandOutcome::Default
    );
    let xyz = Command::Transfer {
        from: Pool::Perp(String::new()),
        to: Pool::Perp("xyz".into()),
        token: TokenRef {
            name: "USDC".into(),
            index: 0,
        },
        amount: dec!(2000),
    };
    assert_eq!(h.cmd(A, xyz).0, CommandOutcome::Default);
    assert_eq!(h.e.challenge_equity(A), Some(dec!(10000)));
    let (st, _) = h.place(A, limit(XYZ, Side::Bid, dec!(25375), dec!(0.5), Tif::Ioc));
    assert!(matches!(st, PlaceStatus::Filled { .. }), "{st:?}");
    assert_eq!(breach(&h), None);
    // Mark 25000 from an entry of 25375: 0.5 × 375 = 187.5 lost, over the 100 drawdown.
    h.ev(ctx(XYZ, 2000, dec!(25000), dec!(25000)));
    let b = breach(&h).expect("a builder-dex loss breaches");
    assert_eq!(b.rule, ChallengeRule::MaxDrawdown);
    assert!(b.loss > dec!(187.5), "{b:?}");
}

#[test]
fn limits_must_be_positive() {
    let mut h = H::new();
    h.open(A, dec!(10000));
    for bad in [dec!(0), dec!(-1)] {
        assert_eq!(
            h.cmd(A, rules(None, Some(bad), None)).0,
            CommandOutcome::Error("Shadowbook: challenge limits must be positive amounts".into())
        );
    }
    assert_eq!(h.e.challenge(A), None);
}

#[test]
fn a_restored_snapshot_breaches_identically() {
    let mut h = H::new();
    long_half(&mut h, rules(Some(dec!(500)), Some(dec!(800)), None));
    h.ev(ctx(BTC, 2000, dec!(58200), dec!(58200)));
    let text = serde_json::to_string(&h.e).unwrap();
    let mut restored: Engine = serde_json::from_str(&text).unwrap();
    assert_eq!(serde_json::to_string(&restored).unwrap(), text);
    let ev = ctx(BTC, 4000, dec!(58100), dec!(58100));
    let fx = h.ev(ev.clone());
    assert_eq!(restored.apply_event(&ev), fx);
    assert!(breach(&h).is_some());
    assert_eq!(
        serde_json::to_string(&restored).unwrap(),
        serde_json::to_string(&h.e).unwrap()
    );
}

#[test]
fn what_the_book_cannot_absorb_is_sent_again_every_second() {
    let mut h = H::new();
    long_half(&mut h, rules(Some(dec!(500)), None, None));
    // A thin book: only 0.2 BTC bid when the breach comes.
    h.ev(book(
        BTC,
        3000,
        &[(dec!(58099), dec!(0.2))],
        &[(dec!(58101), dec!(1.0))],
    ));
    let fx = h.ev(ctx(BTC, 4000, dec!(58100), dec!(58100)));
    assert!(breach(&h).is_some());
    let closes = fills_of(&fx);
    assert_eq!(closes.len(), 1);
    assert_eq!(closes[0].sz, dec!(0.2));
    let left = |h: &H| {
        h.e.clearinghouse_state(A)
            .asset_positions
            .first()
            .map(|p| p.szi)
    };
    assert_eq!(left(&h), Some(dec!(0.3)));

    // The book refills 500 ms later: too soon to send again.
    let fx = h.ev(book(
        BTC,
        4500,
        &[(dec!(58098), dec!(1.0))],
        &[(dec!(58101), dec!(1.0))],
    ));
    assert!(fills_of(&fx).is_empty());
    assert_eq!(left(&h), Some(dec!(0.3)));

    // One second after the breach the rest is sent and sold into the 58098 bid.
    let fx = h.ev(book(
        BTC,
        5000,
        &[(dec!(58098), dec!(1.0))],
        &[(dec!(58101), dec!(1.0))],
    ));
    let closes = fills_of(&fx);
    assert_eq!(closes.len(), 1, "{fx:?}");
    assert_eq!((closes[0].px, closes[0].sz), (dec!(58098), dec!(0.3)));
    assert_eq!(left(&h), None);
    assert_eq!(h.e.challenge(A).and_then(|c| c.last_close_ms), Some(5000));
}

/// `POST /shadowbook/accounts/<addr>/fund` on an address the engine has not seen opens it with
/// just that amount, in the mode new accounts start in (`--unified-accounts`). It used to open
/// it in the default mode whatever the server was told.
#[test]
fn funding_a_new_address_opens_it_in_the_configured_mode() {
    let mut h = H::with(EngineConfig {
        new_account_mode: Abstraction::Unified,
        ..EngineConfig::default()
    });
    assert_eq!(
        h.cmd(A, Command::Fund { amount: dec!(500) }).0,
        CommandOutcome::Default
    );
    let acct = h.e.account(A).expect("opened");
    assert_eq!(acct.abstraction, Abstraction::Unified);
    assert_eq!(acct.cash, dec!(500));
}
