//! The scope on the recorded demo session (`fixtures/sessions/demo`): what the main screen
//! shows at several cursor positions, every terminal size, the overlays, and the keys.
//!
//! `docs/img/scope.txt` is the main screen at 120x36 and is checked here as a snapshot; after
//! a deliberate change to the drawing, rewrite it with
//! `SB_WRITE_SCOPE=1 cargo test -p shadowbook-tui --test scope`.

use std::path::PathBuf;
use std::time::Duration;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use sb_tui::{App, Liquidity, Model, Overlay, Panel, Theme, ui};

fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn demo() -> App {
    let model = Model::open(repo().join("fixtures/sessions/demo")).expect("demo session opens");
    App::new(model, Theme::carbon())
}

fn render(app: &mut App, w: u16, h: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
    terminal.draw(|f| ui::draw(app, f)).unwrap();
    ui::buffer_text(terminal.backend().buffer())
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn shift(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::SHIFT)
}

/// The cursor `secs` into the session.
fn at(app: &mut App, secs: u64) {
    let t = app.model.start_ms + secs * 1000;
    app.set_cursor(t);
}

#[test]
fn the_demo_session_loads_with_its_trades_and_notes() {
    let app = demo();
    let m = &app.model;
    assert_eq!(m.session.id(), "demo");
    assert!(m.session.is_closed());
    assert_eq!(m.coins, ["BTC"]);
    assert_eq!(m.accounts.len(), 2, "the bot and a second account");
    let span = m.end_ms - m.start_ms;
    assert!(
        (180_000..200_000).contains(&span),
        "about 190 s, got {span}"
    );
    assert_eq!(m.step_times.len() as u64, m.session.steps());

    // The bot is the busiest account, so it is selected first.
    let bot = app.account().unwrap().to_string();
    let fills: Vec<_> = m.fills_of(&bot).collect();
    assert!(
        fills
            .iter()
            .any(|f| f.liquidity == Liquidity::Taker && f.buy)
    );
    assert!(fills.iter().any(|f| f.liquidity == Liquidity::Queue));
    // The stop fired: a taker sell of the rest of the long at a loss.
    assert!(
        fills
            .iter()
            .any(|f| !f.buy && f.liquidity == Liquidity::Taker && f.closed_pnl.is_sign_negative())
    );
    // Fills of one order at one moment are merged into a row.
    assert!(fills.iter().any(|f| f.pieces > 1));
    assert_eq!(m.annotations_of(&bot).count(), 9);
    assert_eq!(m.session.annotations().len(), 10);

    // Equity starts at the starting balance and ends where the engine does.
    assert_eq!(m.starting_equity(&bot), Some(10_000.0));
    let end = m.session.state_at(m.end_ms).unwrap();
    let last = end
        .account(&bot)
        .unwrap()
        .equity
        .to_string()
        .parse::<f64>()
        .unwrap();
    assert!((m.equity_at(&bot, m.end_ms).unwrap() - last).abs() < 1e-6);
}

#[test]
fn the_main_screen_at_the_start() {
    let mut app = demo();
    let screen = render(&mut app, 120, 36);
    for want in [
        "SHADOWBOOK",
        "BTC",
        "T+0:00.0 / 3:10.1",
        "❚❚ 1×",
        "EQUITY  0x",
        "POSITIONS",
        "flat",
        "no open orders",
        "no fills yet",
        "BOOK  BTC",
        "no annotations yet at this moment",
        "TIMELINE",
        "TAPE",
        "q quit",
    ] {
        assert!(screen.contains(want), "{want:?} missing:\n{screen}");
    }
}

#[test]
fn the_main_screen_after_the_entry() {
    let mut app = demo();
    at(&mut app, 10);
    let screen = render(&mut app, 120, 36);
    for want in [
        "T+0:10.0",
        "+0.30000",
        "59,235.0",
        "STOP MKT",
        "59,195.0",
        "ALO",
        "59,262.0",
        "spread 1.0",
        "TAKER",
        "Open Long",
        "DECISION",
        "BUY 0.3 BTC IOC, stop 59,195",
        "RESPONSE",
        "→ oid 1",
        "1/8",
    ] {
        assert!(screen.contains(want), "{want:?} missing:\n{screen}");
    }
    // The stop has not fired yet, and the short is still to come.
    assert!(!screen.contains("Open Short"), "{screen}");
}

#[test]
fn the_main_screen_at_the_end() {
    let mut app = demo();
    app.handle_key(key(KeyCode::Char('G')));
    let screen = render(&mut app, 120, 36);
    for want in [
        "T+3:10.1 / 3:10.1",
        "flat",
        "no open orders",
        "Close Short",
        "QUEUE~",
        "+15.00",
        "8/8",
        "9/9",
    ] {
        assert!(screen.contains(want), "{want:?} missing:\n{screen}");
    }
}

#[test]
fn the_main_screen_matches_the_readme_snapshot() {
    let mut app = demo();
    at(&mut app, 140);
    let screen = render(&mut app, 120, 36);
    let path = repo().join("docs/img/scope.txt");
    if std::env::var_os("SB_WRITE_SCOPE").is_some() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &screen).unwrap();
    }
    let saved = std::fs::read_to_string(&path).expect("docs/img/scope.txt exists");
    assert_eq!(
        screen, saved,
        "the main screen changed; see the module docs"
    );
}

#[test]
fn every_terminal_size_draws_without_panicking() {
    let mut app = demo();
    at(&mut app, 100);
    for w in [
        0u16, 1, 2, 10, 39, 40, 41, 60, 79, 80, 81, 100, 120, 200, 300,
    ] {
        for h in [0u16, 1, 2, 5, 11, 12, 13, 20, 23, 24, 25, 36, 60, 100] {
            render(&mut app, w, h);
            app.overlay = Some(Overlay::Help);
            render(&mut app, w, h);
            app.overlay = Some(Overlay::Accounts { selected: 1 });
            render(&mut app, w, h);
            app.overlay = None;
        }
    }
    let tiny = render(&mut app, 39, 11);
    assert!(tiny.contains("Terminal too small"), "{tiny}");
    let compact = render(&mut app, 79, 23);
    assert!(compact.contains("EQUITY"), "{compact}");
    assert!(compact.contains("FILLS"), "the timeline still shows");
    assert!(!compact.contains("POSITIONS"), "{compact}");
    assert!(compact.contains("80x24 shows every panel"), "{compact}");
    let full = render(&mut app, 80, 24);
    assert!(
        full.contains("POSITIONS") && full.contains("AGENT"),
        "{full}"
    );
}

#[test]
fn overlays_draw_over_the_panels() {
    let mut app = demo();
    app.handle_key(key(KeyCode::Char('?')));
    let help = render(&mut app, 120, 36);
    assert!(help.contains("keys and colours"), "{help}");
    assert!(help.contains("QUEUE~ CHURN~ fills are modelled"), "{help}");
    app.handle_key(key(KeyCode::Esc));
    assert_eq!(app.overlay, None);

    app.handle_key(key(KeyCode::Char('a')));
    let accounts = render(&mut app, 120, 36);
    assert!(accounts.contains("ACCOUNT"), "{accounts}");
    assert!(accounts.contains("8 fills"), "{accounts}");
    app.handle_key(key(KeyCode::Esc));

    app.handle_key(key(KeyCode::Char('/')));
    for c in "soon".chars() {
        app.handle_key(key(KeyCode::Char(c)));
    }
    app.handle_key(key(KeyCode::Enter));
    let jump = render(&mut app, 120, 36);
    assert!(
        jump.contains("JUMP TO") && jump.contains("not a time"),
        "{jump}"
    );
}

#[test]
fn keys_play_step_jump_and_choose() {
    let mut app = demo();
    let start = app.model.start_ms;

    // Space plays; time advances at the playback speed; ] and [ change it.
    app.handle_key(key(KeyCode::Char(' ')));
    assert!(app.playing);
    app.tick(Duration::from_millis(500));
    assert_eq!(app.cursor_ms, start + 500);
    app.handle_key(key(KeyCode::Char(']')));
    app.handle_key(key(KeyCode::Char(']')));
    assert_eq!(app.speed(), 5.0);
    app.tick(Duration::from_secs(1));
    assert_eq!(app.cursor_ms, start + 5_500);
    app.handle_key(key(KeyCode::Char('[')));
    assert_eq!(app.speed(), 2.0);
    app.handle_key(key(KeyCode::Char(' ')));
    assert!(!app.playing);
    app.tick(Duration::from_secs(1));
    assert_eq!(app.cursor_ms, start + 5_500, "paused");

    // Arrows step; g and G go to the ends.
    let step = app.step_ms();
    app.handle_key(key(KeyCode::Right));
    assert_eq!(app.cursor_ms, start + 5_500 + step);
    app.handle_key(key(KeyCode::Left));
    app.handle_key(key(KeyCode::Left));
    assert_eq!(app.cursor_ms, start + 5_500 - step);
    app.handle_key(key(KeyCode::Char('G')));
    assert_eq!(app.cursor_ms, app.model.end_ms);
    app.handle_key(key(KeyCode::Right));
    assert_eq!(app.cursor_ms, app.model.end_ms, "clamped");
    app.handle_key(key(KeyCode::Char('g')));
    assert_eq!(app.cursor_ms, start);

    // Shift+arrows jump between the selected account's fills and annotations.
    let marks = app.mark_times();
    assert!(marks.len() >= 10);
    app.handle_key(shift(KeyCode::Right));
    assert_eq!(app.cursor_ms, marks[0]);
    app.handle_key(shift(KeyCode::Right));
    assert_eq!(app.cursor_ms, marks[1]);
    app.handle_key(shift(KeyCode::Left));
    assert_eq!(app.cursor_ms, marks[0]);
    app.handle_key(shift(KeyCode::Left));
    assert_eq!(app.cursor_ms, marks[0], "nothing earlier");
    assert!(app.message.as_deref().unwrap().contains("no earlier"));
    app.handle_key(key(KeyCode::Char('n')));
    assert_eq!(app.cursor_ms, marks[1]);

    // Playing from the end starts over; playback stops at the end.
    app.handle_key(key(KeyCode::Char('G')));
    app.handle_key(key(KeyCode::Char(' ')));
    assert_eq!(app.cursor_ms, start);
    app.tick(Duration::from_secs(10_000));
    assert_eq!(app.cursor_ms, app.model.end_ms);
    assert!(!app.playing);

    // Tab cycles the panels both ways.
    assert_eq!(app.focus, Panel::Equity);
    app.handle_key(key(KeyCode::Tab));
    assert_eq!(app.focus, Panel::Positions);
    app.handle_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT));
    app.handle_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT));
    assert_eq!(app.focus, Panel::Agent);
    app.handle_key(key(KeyCode::Down));
    assert_eq!(app.notes_scroll, 1);

    // a chooses the account, c the coin.
    let first = app.account().unwrap().to_string();
    app.handle_key(key(KeyCode::Char('a')));
    app.handle_key(key(KeyCode::Down));
    app.handle_key(key(KeyCode::Down));
    assert_eq!(
        app.overlay,
        Some(Overlay::Accounts { selected: 1 }),
        "clamped"
    );
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(app.overlay, None);
    assert_ne!(app.account().unwrap(), first);
    app.handle_key(key(KeyCode::Char('c')));
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(app.coin(), Some("BTC"));

    // / jumps to a typed time.
    app.handle_key(key(KeyCode::Char('/')));
    for c in "1:00".chars() {
        app.handle_key(key(KeyCode::Char(c)));
    }
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(app.cursor_ms, start + 60_000);

    // ? opens help, any key closes it, q quits.
    app.handle_key(key(KeyCode::Char('?')));
    assert_eq!(app.overlay, Some(Overlay::Help));
    app.handle_key(key(KeyCode::Char('x')));
    assert_eq!(app.overlay, None);
    assert!(!app.quit);
    app.handle_key(key(KeyCode::Char('q')));
    assert!(app.quit);
}

#[test]
fn scrolling_stops_at_the_last_row_so_up_moves_at_once() {
    let mut app = demo();
    app.set_cursor(app.model.end_ms);
    let acct = app.account().unwrap().to_string();
    let fills = app.model.fills_of(&acct).count();
    let notes = app.model.annotations_of(&acct).count();
    assert!(fills > 1 && notes > 1);

    while app.focus != Panel::Fills {
        app.handle_key(key(KeyCode::Tab));
    }
    for _ in 0..100 {
        app.handle_key(key(KeyCode::Down));
    }
    assert_eq!(app.fills_scroll, fills - 1);
    app.handle_key(key(KeyCode::Up));
    assert_eq!(app.fills_scroll, fills - 2, "one press up moves the list");

    while app.focus != Panel::Agent {
        app.handle_key(key(KeyCode::Tab));
    }
    for _ in 0..100 {
        app.handle_key(key(KeyCode::Down));
    }
    assert_eq!(app.notes_scroll, notes - 1);
    app.handle_key(key(KeyCode::Up));
    assert_eq!(app.notes_scroll, notes - 2);
}

#[test]
fn tape_density_counts_every_step_once() {
    let app = demo();
    let m = &app.model;
    for buckets in [1usize, 2, 7, 33, 113, 500, 4000] {
        let mut naive = vec![0u32; buckets];
        for t in &m.step_times {
            if let Some(b) = m.bucket(*t, buckets) {
                naive[b] += 1;
            }
        }
        assert_eq!(m.density(buckets), naive, "{buckets} buckets");
    }
    assert!(m.density(0).is_empty());
}

#[test]
fn the_compact_status_bar_keeps_a_gap_before_the_keys() {
    let mut app = demo();
    let screen = render(&mut app, 40, 12);
    let status = screen.lines().nth(11).unwrap();
    assert!(
        !status.contains("panel?"),
        "message runs into the keys: {status:?}"
    );
}

#[test]
fn the_cursor_label_on_the_axis_is_not_glued_to_a_cut_tick_label() {
    let mut app = demo();
    let span = app.model.end_ms - app.model.start_ms;
    // Compact screens (14 rows) keep this cheap; the timeline is drawn the same way.
    for w in (40u16..=260).step_by(3) {
        for frac in [0u64, 50, 97, 100] {
            app.set_cursor(app.model.start_ms + span * frac / 100);
            let screen = render(&mut app, w, 14);
            let axis = screen.lines().nth(12).unwrap();
            let label = format!(
                " {}",
                sb_tui::fmt::offset(app.cursor_ms - app.model.start_ms)
            );
            let at = axis
                .find(&label)
                .unwrap_or_else(|| panic!("{w} wide at {frac}%: no {label:?} in {axis:?}"));
            // A whole tick label such as `0:16` may stand before it; a cut one (`0:`) may not.
            let before = axis[..at].trim_end_matches(' ');
            assert!(!before.ends_with(':'), "{w} wide at {frac}%: {axis:?}");
        }
    }
}

fn engine_json(e: &sb_engine::Engine) -> String {
    serde_json::to_string(e).unwrap()
}

/// Playback moves the state at the cursor forward step by step; it must always be the state a
/// fresh rebuild gives, also after jumping back.
#[test]
fn playback_steps_the_state_forward_and_matches_a_rebuild() {
    let mut app = demo();
    app.speed = 6; // 20x
    app.handle_key(key(KeyCode::Char(' ')));
    let mut checked = 0;
    for i in 0..400 {
        app.tick(Duration::from_millis(33));
        if i % 37 == 0 {
            let cursor = app.cursor_ms;
            let ours = engine_json(&app.state().expect("state").engine);
            let fresh = app.model.session.state_at(cursor).unwrap();
            assert_eq!(ours, engine_json(&fresh.engine), "at {cursor}");
            checked += 1;
        }
        if i == 200 {
            at(&mut app, 10);
        }
    }
    assert!(checked >= 10);
    let cursor = app.cursor_ms;
    let state = app.state().expect("state");
    assert_eq!(state.time_ms, cursor);
}

#[test]
fn tab_stays_on_the_chart_when_only_the_chart_shows() {
    let mut app = demo();
    render(&mut app, 79, 23);
    assert!(app.compact);
    app.handle_key(key(KeyCode::Tab));
    assert_eq!(app.focus, Panel::Equity);
    app.handle_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT));
    assert_eq!(app.focus, Panel::Equity);
    render(&mut app, 120, 36);
    assert!(!app.compact);
    app.handle_key(key(KeyCode::Tab));
    assert_eq!(app.focus, Panel::Positions);
}

/// `scope --live`: the session is read as it grows, only the new part each time, and ends up
/// exactly where reading it whole would.
#[test]
fn a_growing_session_is_followed_incrementally() {
    let src = repo().join("fixtures/sessions/demo");
    let tmp = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "sb-tui-live-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let dir = tmp.join("demo");
    std::fs::create_dir_all(&dir).unwrap();
    let text = std::fs::read(src.join(sb_recorder::segment_name(0))).unwrap();
    // The first third, cut in the middle of a line, as a recorder mid-write leaves it.
    let cut = text.len() / 3;
    let seg = dir.join(sb_recorder::segment_name(0));
    std::fs::write(&seg, &text[..cut]).unwrap();

    let mut app = App::new(Model::open(&dir).unwrap(), Theme::carbon());
    app.live = true;
    app.follow = true;
    app.cursor_ms = app.model.end_ms;
    let early_steps = app.model.step_times.len();
    let early_end = app.model.end_ms;
    assert!(early_steps > 0);
    app.state().expect("state at the live end");
    assert!(!app.refresh(), "nothing new yet");

    for upto in [text.len() * 2 / 3, text.len()] {
        std::fs::write(&seg, &text[..upto]).unwrap();
        assert!(app.refresh(), "the session grew");
        let cursor = app.cursor_ms;
        let ours = engine_json(&app.state().expect("state").engine);
        assert_eq!(cursor, app.model.end_ms, "following the newest moment");
        assert_eq!(
            ours,
            engine_json(&app.model.session.state_at(cursor).unwrap().engine)
        );
    }
    assert!(app.model.end_ms > early_end);
    let whole = Model::open(&src).unwrap();
    let m = &app.model;
    assert_eq!(m.step_times, whole.step_times);
    assert_eq!(m.fills, whole.fills);
    assert_eq!(m.accounts, whole.accounts);
    assert_eq!(m.coins, whole.coins);
    assert_eq!(m.end_ms, whole.end_ms);
    assert!(
        m.session.warnings().is_empty(),
        "{:?}",
        m.session.warnings()
    );
    for a in &whole.accounts {
        assert_eq!(
            m.equity_at(a, whole.end_ms),
            whole.equity_at(a, whole.end_ms),
            "{a}"
        );
    }
}

/// PnL after an account reset is measured from the reset, not from the first balance.
#[test]
fn pnl_is_measured_from_the_last_reset() {
    use rust_decimal::Decimal;
    use sb_core::MarketEvent;
    use sb_engine::{Command, Engine, EngineConfig, Submission};
    use sb_recorder::{Input, Recorder, RecorderConfig};

    const A: &str = "0x00000000000000000000000000000000000000aa";
    let tmp = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "sb-tui-reset-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let t0 = 1_795_215_000_000u64;
    let mut engine = Engine::new(EngineConfig::default());
    let mut rec = Recorder::create(RecorderConfig::new(&tmp), &engine, t0).unwrap();
    let clock = |t: u64| Input::Event(MarketEvent::Clock { time_ms: t });
    rec.apply(&mut engine, clock(t0)).unwrap();
    rec.apply(
        &mut engine,
        Input::Execute(Submission {
            request_id: 1,
            account: A.into(),
            apply_at: t0,
            command: Command::CreateAccount {
                balance: Some(Decimal::from(1000)),
            },
            tx_hash: None,
        }),
    )
    .unwrap();
    rec.apply(&mut engine, clock(t0 + 10_000)).unwrap();
    rec.apply(
        &mut engine,
        Input::ResetAccount {
            address: A.into(),
            balance: Some(Decimal::from(500)),
        },
    )
    .unwrap();
    // Same timestamp as the reset: both operations must count in log order.
    for (id, command) in [
        Command::Fund {
            amount: Decimal::from(80000),
        },
        Command::Transfer {
            from: sb_engine::Pool::Perp(String::new()),
            to: sb_engine::Pool::Spot,
            token: sb_engine::TokenRef {
                name: "USDC".into(),
                index: 0,
            },
            amount: Decimal::from(1000),
        },
        Command::Fund {
            amount: Decimal::NEGATIVE_ONE,
        },
    ]
    .into_iter()
    .enumerate()
    {
        rec.apply(
            &mut engine,
            Input::Execute(Submission {
                request_id: id as u64 + 2,
                account: A.into(),
                apply_at: t0 + 10_000,
                command,
                tx_hash: None,
            }),
        )
        .unwrap();
    }
    rec.apply(&mut engine, clock(t0 + 20_000)).unwrap();
    let dir = rec.dir().to_path_buf();
    rec.finish(&engine).unwrap();

    let m = Model::open(&dir).unwrap();
    assert_eq!(m.starting_equity(A), Some(1000.0));
    assert_eq!(m.baseline_equity(A, t0 + 5_000), Some(1000.0));
    assert_eq!(m.baseline_equity(A, t0 + 15_000), Some(500.0));
    assert_eq!(m.net_deposits(A, t0 + 5000), 0.0);
    assert_eq!(m.net_deposits(A, t0 + 15000), 79000.0);
    assert_eq!(
        m.pnl(A, m.end_ms, m.equity_at(A, m.end_ms).unwrap()),
        Some(0.0)
    );
    let r = sb_tui::Report::of(&m, "reset");
    assert_eq!(r.accounts[0].net_deposits, 79000.0);
    assert_eq!(r.accounts[0].pnl, 0.0);
    assert_eq!(r.accounts[0].max_drawdown, 0.0);
    assert_eq!(m.last_reset(A, t0 + 15_000), Some((t0 + 10_000, 500.0)));
    assert_eq!(
        m.peak_equity(A, t0 + 15_000),
        Some(500.0),
        "since the reset"
    );
    assert_eq!(m.peak_equity(A, t0 + 5_000), Some(1000.0));
}

#[test]
fn scope_opens_at_the_end_with_every_fill_and_space_replays_from_the_start() {
    let model = Model::open(repo().join("fixtures/sessions/demo")).expect("demo session opens");
    let mut app = App::open(model, Theme::carbon(), false);
    assert_eq!(app.cursor_ms, app.model.end_ms, "opens at the end");
    assert!(!app.live && !app.follow);
    let hint = app.message.clone().expect("a hint while at the end");
    assert!(hint.contains("space"), "{hint}");
    let screen = render(&mut app, 120, 36);
    assert!(screen.contains("end of session"), "{screen}");
    assert!(!screen.contains("no fills yet"), "{screen}");

    app.handle_key(key(KeyCode::Char(' ')));
    assert_eq!(
        app.cursor_ms, app.model.start_ms,
        "space at the end starts over"
    );
    assert!(app.playing);
    assert!(app.message.is_none(), "the hint goes with the first key");

    let model = Model::open(repo().join("fixtures/sessions/demo")).expect("demo session opens");
    let app = App::open(model, Theme::carbon(), true);
    assert_eq!(app.cursor_ms, app.model.end_ms);
    assert!(app.live && app.follow && app.message.is_none());
}
