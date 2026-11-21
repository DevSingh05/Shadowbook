//! The telemetry scope of Shadowbook: a terminal UI that scrubs through a Flight Recorder
//! session like race telemetry.
//!
//! The top bar holds the session, coin, time cursor, playback speed, equity and PnL. The main
//! panel is the equity trace of one account with its fills marked; beside it are the open
//! positions and orders, the fills (with where their liquidity came from, estimated queue fills
//! marked as such), the mirrored book at the cursor with depth bars, and the agent's
//! annotations up to the cursor. Along the bottom, a timeline shows agent notes, fills,
//! liquidations and the density of the tape, with the cursor.
//!
//! [`Model`] is computed once per session (one replay to collect the equity curves and fills);
//! the state at the cursor comes from [`sb_recorder::Session::state_at`], which replays from
//! the nearest checkpoint. Drawing ([`ui::render`]) and keys ([`App::handle_key`]) do not touch
//! the terminal, so both are tested with ratatui's `TestBackend`.

#![warn(missing_docs)]

pub mod app;
pub mod fmt;
pub mod model;
pub mod theme;
pub mod ui;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub use app::{App, Overlay, Panel};
use crossterm::event::{self, Event, KeyEventKind};
pub use model::{FillRow, Liquidity, Model};
pub use theme::Theme;

/// How often a live session is checked for growth.
const LIVE_POLL: Duration = Duration::from_secs(1);

/// Opens `dir` and runs the scope until `q`. With `live`, the session is still being recorded:
/// it is re-read whenever its files grow, and the cursor starts at, and follows, the newest
/// moment.
pub fn run(dir: &Path, live: bool) -> Result<(), Box<dyn std::error::Error>> {
    let model = Model::open(dir)?;
    let mut app = App::new(model, Theme::detect());
    if live {
        app.live = true;
        app.follow = true;
        app.cursor_ms = app.model.end_ms;
    }
    let mut terminal = ratatui::try_init()?;
    let result = event_loop(&mut terminal, &mut app, dir);
    ratatui::restore();
    result
}

fn session_bytes(dir: &Path) -> u64 {
    let mut total = 0;
    let mut n = 0;
    loop {
        let path: PathBuf = dir.join(sb_recorder::segment_name(n));
        match std::fs::metadata(&path) {
            Ok(m) => total += m.len(),
            Err(_) => return total,
        }
        n += 1;
    }
}

fn event_loop(
    terminal: &mut ratatui::DefaultTerminal,
    app: &mut App,
    dir: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut last_tick = Instant::now();
    let mut last_poll = Instant::now();
    let mut bytes = session_bytes(dir);
    loop {
        terminal.draw(|frame| ui::draw(app, frame))?;
        let timeout = if app.playing {
            Duration::from_millis(33)
        } else {
            Duration::from_millis(250)
        };
        if event::poll(timeout)?
            && let Event::Key(key) = event::read()?
            && key.kind != KeyEventKind::Release
        {
            app.handle_key(key);
        }
        if app.quit {
            return Ok(());
        }
        let now = Instant::now();
        app.tick(now - last_tick);
        last_tick = now;
        if app.live && last_poll.elapsed() >= LIVE_POLL {
            last_poll = Instant::now();
            let grown = session_bytes(dir);
            if grown != bytes {
                bytes = grown;
                match Model::open(dir) {
                    Ok(model) => app.replace_model(model),
                    Err(e) => app.message = Some(format!("re-reading the session: {e}")),
                }
            }
        }
    }
}
