//! The scope's state and what each key does. Nothing here touches the terminal, so key handling
//! and playback are tested directly.

use std::time::Duration;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use sb_recorder::StateAt;

use crate::model::Model;
use crate::theme::Theme;

/// Playback speeds, `[` and `]` move through them.
pub const SPEEDS: [f64; 11] = [
    0.25, 0.5, 1.0, 2.0, 5.0, 10.0, 20.0, 50.0, 100.0, 250.0, 1000.0,
];
const DEFAULT_SPEED: usize = 2;

/// The panels, in the order `tab` visits them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Panel {
    /// Equity curve.
    Equity,
    /// Open positions.
    Positions,
    /// Open orders.
    Orders,
    /// Recent fills.
    Fills,
    /// The mirrored book.
    Book,
    /// Agent annotations.
    Agent,
}

impl Panel {
    /// Every panel, in `tab` order.
    pub const ALL: [Panel; 6] = [
        Panel::Equity,
        Panel::Positions,
        Panel::Orders,
        Panel::Fills,
        Panel::Book,
        Panel::Agent,
    ];

    fn index(self) -> usize {
        Panel::ALL.iter().position(|p| *p == self).unwrap_or(0)
    }
}

/// A window over the screen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Overlay {
    /// Keys and colours.
    Help,
    /// Choose the account (`a`).
    Accounts {
        /// Highlighted entry.
        selected: usize,
    },
    /// Choose the coin (`c`).
    Coins {
        /// Highlighted entry.
        selected: usize,
    },
    /// Type a time to jump to (`/`).
    Jump {
        /// What was typed.
        input: String,
        /// Why the last attempt was refused.
        error: Option<String>,
    },
}

/// The whole state of the scope.
pub struct App {
    /// The session.
    pub model: Model,
    /// Colours.
    pub theme: Theme,
    /// The moment shown (exchange time, ms).
    pub cursor_ms: u64,
    /// Playing or paused.
    pub playing: bool,
    /// Index into [`SPEEDS`].
    pub speed: usize,
    /// Panel that `tab` has selected (and that the arrow keys scroll).
    pub focus: Panel,
    /// Index into the model's accounts.
    pub account: usize,
    /// Index into the model's coins.
    pub coin: usize,
    /// Open window, if any.
    pub overlay: Option<Overlay>,
    /// Rows scrolled in the fills panel.
    pub fills_scroll: usize,
    /// Entries scrolled in the agent panel.
    pub notes_scroll: usize,
    /// A one-line message for the status bar.
    pub message: Option<String>,
    /// Set by `q`.
    pub quit: bool,
    /// Attached to a server that is still recording.
    pub live: bool,
    /// While live: stay at the newest moment as the session grows.
    pub follow: bool,
    /// The last screen drawn was too small for the side panels (only the equity chart shows),
    /// so `tab` has nothing to move to.
    pub compact: bool,
    state: Option<StateAt>,
    carry_ms: f64,
}

impl App {
    /// A scope on `model`, with the cursor at the start.
    pub fn new(model: Model, theme: Theme) -> Self {
        let cursor_ms = model.start_ms;
        App {
            model,
            theme,
            cursor_ms,
            playing: false,
            speed: DEFAULT_SPEED,
            focus: Panel::Equity,
            account: 0,
            coin: 0,
            overlay: None,
            fills_scroll: 0,
            notes_scroll: 0,
            message: None,
            quit: false,
            live: false,
            follow: false,
            compact: false,
            state: None,
            carry_ms: 0.0,
        }
    }

    /// A scope as `shadowbook scope` opens it: at the end of the session, so the whole run is
    /// on screen (every fill, the equity trace, the last book) instead of an empty T+0. Space
    /// at the end replays from the start, which the status bar says until the first key. With
    /// `live`, the cursor also follows the newest moment as the session grows.
    pub fn open(model: Model, theme: Theme, live: bool) -> Self {
        let mut app = App::new(model, theme);
        app.cursor_ms = app.model.end_ms;
        if live {
            app.live = true;
            app.follow = true;
        } else if app.model.end_ms > app.model.start_ms {
            app.message =
                Some("end of session: space replays from the start, g jumps to it".into());
        }
        app
    }

    /// The selected account, if the session has any.
    pub fn account(&self) -> Option<&str> {
        self.model.accounts.get(self.account).map(String::as_str)
    }

    /// The selected coin, if the session has market data.
    pub fn coin(&self) -> Option<&str> {
        self.model.coins.get(self.coin).map(String::as_str)
    }

    /// The playback speed.
    pub fn speed(&self) -> f64 {
        SPEEDS[self.speed.min(SPEEDS.len() - 1)]
    }

    /// The engine at the cursor, brought up to date when the cursor moved: forward, only the
    /// steps in between are applied (playback does not rebuild from a checkpoint every frame);
    /// back, it is rebuilt from the nearest checkpoint.
    pub fn state(&mut self) -> Option<&StateAt> {
        let session = &self.model.session;
        let result = match self.state.as_mut() {
            Some(s) if s.time_ms == self.cursor_ms => Ok(()),
            Some(s) => session.advance(s, self.cursor_ms),
            None => session.state_at(self.cursor_ms).map(|s| {
                self.state = Some(s);
            }),
        };
        if let Err(e) = result {
            self.message = Some(format!("cannot rebuild the state: {e}"));
            self.state = None;
        }
        self.state.as_ref()
    }

    /// The state computed for the current cursor, if any (see [`App::state`]).
    pub fn cached_state(&self) -> Option<&StateAt> {
        self.state.as_ref().filter(|s| s.time_ms == self.cursor_ms)
    }

    /// Swaps in a re-read session, keeping the selections.
    pub fn replace_model(&mut self, model: Model) {
        let account = self.account().map(str::to_string);
        let coin = self.coin().map(str::to_string);
        let at_end = self.cursor_ms >= self.model.end_ms;
        self.model = model;
        self.state = None;
        self.reselect(account, coin, at_end);
    }

    /// Live mode: reads what the recorder added since the last look (only that) and keeps the
    /// selections; the state at the cursor stays valid and is moved forward from where it is.
    /// Returns true when the session grew.
    pub fn refresh(&mut self) -> bool {
        let account = self.account().map(str::to_string);
        let coin = self.coin().map(str::to_string);
        let at_end = self.cursor_ms >= self.model.end_ms;
        match self.model.refresh() {
            Ok(true) => {
                self.reselect(account, coin, at_end);
                true
            }
            Ok(false) => false,
            Err(e) => {
                self.message = Some(format!("re-reading the session: {e}"));
                false
            }
        }
    }

    fn reselect(&mut self, account: Option<String>, coin: Option<String>, at_end: bool) {
        self.account = account
            .and_then(|a| self.model.accounts.iter().position(|x| *x == a))
            .unwrap_or(0);
        self.coin = coin
            .and_then(|c| self.model.coins.iter().position(|x| *x == c))
            .unwrap_or(0);
        if self.follow && at_end {
            self.cursor_ms = self.model.end_ms;
        } else {
            self.set_cursor(self.cursor_ms);
        }
    }

    /// The distance one arrow press moves: 1/240 of the session, at least 100 ms.
    pub fn step_ms(&self) -> u64 {
        (self.model.span_ms() / 240).max(100)
    }

    /// Moves the cursor, clamped to the session.
    pub fn set_cursor(&mut self, t: u64) {
        self.cursor_ms = t.clamp(self.model.start_ms, self.model.end_ms);
        self.fills_scroll = 0;
        self.notes_scroll = 0;
    }

    /// Advances playback by `elapsed` wall time.
    pub fn tick(&mut self, elapsed: Duration) {
        if !self.playing {
            return;
        }
        self.carry_ms += elapsed.as_secs_f64() * 1000.0 * self.speed();
        let whole = self.carry_ms.floor();
        self.carry_ms -= whole;
        let next = self.cursor_ms.saturating_add(whole as u64);
        self.set_cursor(next);
        if self.cursor_ms >= self.model.end_ms && !(self.live && self.follow) {
            self.playing = false;
        }
    }

    /// The times of the selected account's fills, liquidations and annotations, in order.
    pub fn mark_times(&self) -> Vec<u64> {
        let mut times: Vec<u64> = match self.account() {
            Some(a) => self
                .model
                .fills_of(a)
                .map(|f| f.time_ms)
                .chain(self.model.annotations_of(a).map(|n| n.time_ms))
                .chain(
                    self.model
                        .liquidations
                        .iter()
                        .filter(|l| l.account == a)
                        .map(|l| l.time_ms),
                )
                .collect(),
            None => self
                .model
                .session
                .annotations()
                .iter()
                .map(|n| n.time_ms)
                .collect(),
        };
        times.sort_unstable();
        times.dedup();
        times
    }

    fn jump_mark(&mut self, forward: bool) {
        let times = self.mark_times();
        let target = if forward {
            times.into_iter().find(|t| *t > self.cursor_ms)
        } else {
            times.into_iter().rev().find(|t| *t < self.cursor_ms)
        };
        match target {
            Some(t) => self.set_cursor(t),
            None => {
                self.message = Some(
                    if forward {
                        "no later fill or annotation"
                    } else {
                        "no earlier fill or annotation"
                    }
                    .to_string(),
                );
            }
        }
    }

    /// Handles one key press.
    pub fn handle_key(&mut self, key: KeyEvent) {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            self.quit = true;
            return;
        }
        if let Some(overlay) = self.overlay.take() {
            self.overlay = self.overlay_key(overlay, key);
            return;
        }
        self.message = None;
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        match key.code {
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Char(' ') => {
                if !self.playing && self.cursor_ms >= self.model.end_ms && !self.live {
                    self.set_cursor(self.model.start_ms);
                }
                self.playing = !self.playing;
                self.carry_ms = 0.0;
            }
            KeyCode::Left if shift => self.jump_mark(false),
            KeyCode::Right if shift => self.jump_mark(true),
            KeyCode::Char('p') => self.jump_mark(false),
            KeyCode::Char('n') => self.jump_mark(true),
            KeyCode::Left | KeyCode::Char('h') => {
                self.follow = false;
                self.set_cursor(self.cursor_ms.saturating_sub(self.step_ms()));
            }
            KeyCode::Right | KeyCode::Char('l') => {
                self.set_cursor(self.cursor_ms.saturating_add(self.step_ms()));
            }
            KeyCode::Char('[') => self.speed = self.speed.saturating_sub(1),
            KeyCode::Char(']') => self.speed = (self.speed + 1).min(SPEEDS.len() - 1),
            KeyCode::Char('g') | KeyCode::Home => {
                self.follow = false;
                self.set_cursor(self.model.start_ms);
            }
            KeyCode::Char('G') | KeyCode::End => {
                self.set_cursor(self.model.end_ms);
                self.follow = self.live;
            }
            // Only the equity chart shows on a small screen: nothing else to focus.
            KeyCode::Tab | KeyCode::BackTab if self.compact => {
                self.focus = Panel::Equity;
                self.message = Some("80x24 shows every panel".to_string());
            }
            KeyCode::Tab => {
                self.focus = Panel::ALL[(self.focus.index() + 1) % Panel::ALL.len()];
            }
            KeyCode::BackTab => {
                let n = Panel::ALL.len();
                self.focus = Panel::ALL[(self.focus.index() + n - 1) % n];
            }
            KeyCode::Up | KeyCode::Char('k') => self.scroll(-1),
            KeyCode::Down | KeyCode::Char('j') => self.scroll(1),
            KeyCode::Char('a') => {
                if self.model.accounts.is_empty() {
                    self.message = Some("no accounts in this session".to_string());
                } else {
                    self.overlay = Some(Overlay::Accounts {
                        selected: self.account,
                    });
                }
            }
            KeyCode::Char('c') => {
                if self.model.coins.is_empty() {
                    self.message = Some("no market data in this session".to_string());
                } else {
                    self.overlay = Some(Overlay::Coins {
                        selected: self.coin,
                    });
                }
            }
            KeyCode::Char('/') => {
                self.overlay = Some(Overlay::Jump {
                    input: String::new(),
                    error: None,
                });
            }
            KeyCode::Char('?') => self.overlay = Some(Overlay::Help),
            _ => {}
        }
    }

    fn scroll(&mut self, by: isize) {
        // Kept within what the panel can show (its rows at or before the cursor), so a press
        // up always moves the list, however far down was pressed before.
        let rows = match (self.focus, self.account()) {
            (Panel::Fills, Some(a)) => self
                .model
                .fills_of(a)
                .filter(|f| f.time_ms <= self.cursor_ms)
                .count(),
            (Panel::Fills, None) => 0,
            (Panel::Agent, Some(a)) => self
                .model
                .annotations_of(a)
                .filter(|n| n.time_ms <= self.cursor_ms)
                .count(),
            (Panel::Agent, None) => self
                .model
                .session
                .annotations()
                .iter()
                .filter(|n| n.time_ms <= self.cursor_ms)
                .count(),
            _ => return,
        };
        let field = match self.focus {
            Panel::Fills => &mut self.fills_scroll,
            _ => &mut self.notes_scroll,
        };
        *field = field.saturating_add_signed(by).min(rows.saturating_sub(1));
    }

    fn overlay_key(&mut self, overlay: Overlay, key: KeyEvent) -> Option<Overlay> {
        let list_len = match &overlay {
            Overlay::Accounts { .. } => self.model.accounts.len(),
            Overlay::Coins { .. } => self.model.coins.len(),
            _ => 0,
        };
        match overlay {
            Overlay::Help => match key.code {
                KeyCode::Char('q') => {
                    self.quit = true;
                    None
                }
                _ => None,
            },
            Overlay::Accounts { selected } | Overlay::Coins { selected } => {
                let is_accounts = matches!(overlay, Overlay::Accounts { .. });
                let rebuild = |selected| {
                    if is_accounts {
                        Overlay::Accounts { selected }
                    } else {
                        Overlay::Coins { selected }
                    }
                };
                match key.code {
                    KeyCode::Esc | KeyCode::Char('q') => None,
                    KeyCode::Up | KeyCode::Char('k') => Some(rebuild(selected.saturating_sub(1))),
                    KeyCode::Down | KeyCode::Char('j') => {
                        Some(rebuild((selected + 1).min(list_len.saturating_sub(1))))
                    }
                    KeyCode::Enter => {
                        if is_accounts {
                            self.account = selected;
                        } else {
                            self.coin = selected;
                        }
                        self.fills_scroll = 0;
                        self.notes_scroll = 0;
                        None
                    }
                    _ => Some(rebuild(selected)),
                }
            }
            Overlay::Jump { mut input, error } => match key.code {
                KeyCode::Esc => None,
                KeyCode::Enter => match parse_jump(&input, self.cursor_ms, self.model.start_ms) {
                    Ok(t) => {
                        self.follow = false;
                        self.set_cursor(t);
                        None
                    }
                    Err(e) => Some(Overlay::Jump {
                        input,
                        error: Some(e),
                    }),
                },
                KeyCode::Backspace => {
                    input.pop();
                    Some(Overlay::Jump { input, error: None })
                }
                KeyCode::Char(c) if !c.is_control() && input.len() < 32 => {
                    input.push(c);
                    Some(Overlay::Jump { input, error: None })
                }
                _ => Some(Overlay::Jump { input, error }),
            },
        }
    }
}

/// Parses what `/` accepts into an exchange time:
///
/// - `1:23`, `1:23.5`, `1:02:03`: an offset from the session start, as the scope shows times;
/// - `90s`, `2m`, `1.5m`, `1h`: the same, with a unit;
/// - `+30s`, `-1m`: relative to the cursor;
/// - `09:43:27Z`: a UTC time of day on the session's first day;
/// - a Unix millisecond timestamp.
pub fn parse_jump(input: &str, cursor_ms: u64, start_ms: u64) -> Result<u64, String> {
    let s = input.trim();
    if s.is_empty() {
        return Err("type a time".to_string());
    }
    let bad = || format!("not a time: {s:?} (try 1:23, 90s, +30s or 09:43:27Z)");
    if let Some(clock) = s.strip_suffix(['Z', 'z']) {
        let of_day = parse_hms(clock).ok_or_else(bad)?;
        let day = start_ms - start_ms % 86_400_000;
        return Ok(day + of_day);
    }
    if let Some(rest) = s.strip_prefix('+') {
        return Ok(cursor_ms.saturating_add(parse_duration(rest).ok_or_else(bad)?));
    }
    if let Some(rest) = s.strip_prefix('-') {
        return Ok(cursor_ms.saturating_sub(parse_duration(rest).ok_or_else(bad)?));
    }
    if s.len() >= 12
        && s.chars().all(|c| c.is_ascii_digit())
        && let Ok(ms) = s.parse::<u64>()
    {
        return Ok(ms);
    }
    Ok(start_ms.saturating_add(parse_duration(s).ok_or_else(bad)?))
}

fn parse_duration(s: &str) -> Option<u64> {
    let s = s.trim();
    if s.contains(':') {
        return parse_hms(s);
    }
    let (num, unit) = match s.find(|c: char| c.is_ascii_alphabetic()) {
        Some(i) => (&s[..i], &s[i..]),
        None => (s, "s"),
    };
    let n: f64 = num
        .parse()
        .ok()
        .filter(|n: &f64| n.is_finite() && *n >= 0.0)?;
    let scale = match unit {
        "ms" => 1.0,
        "s" => 1000.0,
        "m" | "min" => 60_000.0,
        "h" => 3_600_000.0,
        _ => return None,
    };
    Some((n * scale).round() as u64)
}

fn parse_hms(s: &str) -> Option<u64> {
    let parts: Vec<&str> = s.split(':').collect();
    if parts.is_empty() || parts.len() > 3 {
        return None;
    }
    let secs: f64 = parts
        .last()?
        .parse()
        .ok()
        .filter(|v: &f64| v.is_finite() && *v >= 0.0)?;
    let mut total = secs * 1000.0;
    let mut scale = 60_000.0;
    for p in parts.iter().rev().skip(1) {
        let v: u64 = p.parse().ok()?;
        total += v as f64 * scale;
        scale *= 60.0;
    }
    Some(total.round() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jump_accepts_offsets_units_relative_and_clock_times() {
        let start = 1_795_215_807_265;
        let cursor = start + 60_000;
        assert_eq!(parse_jump("1:23", cursor, start), Ok(start + 83_000));
        assert_eq!(parse_jump("1:23.5", cursor, start), Ok(start + 83_500));
        assert_eq!(parse_jump("1:00:00", cursor, start), Ok(start + 3_600_000));
        assert_eq!(parse_jump("90s", cursor, start), Ok(start + 90_000));
        assert_eq!(parse_jump("1.5m", cursor, start), Ok(start + 90_000));
        assert_eq!(parse_jump("45", cursor, start), Ok(start + 45_000));
        assert_eq!(parse_jump("+30s", cursor, start), Ok(cursor + 30_000));
        assert_eq!(parse_jump("-1m", cursor, start), Ok(cursor - 60_000));
        let day = start - start % 86_400_000;
        assert_eq!(
            parse_jump("09:45:00Z", cursor, start),
            Ok(day + (9 * 3600 + 45 * 60) * 1000)
        );
        assert_eq!(
            parse_jump("1795215900000", cursor, start),
            Ok(1_795_215_900_000)
        );
        assert!(parse_jump("", cursor, start).is_err());
        assert!(parse_jump("soon", cursor, start).is_err());
        assert!(parse_jump("5parsecs", cursor, start).is_err());
    }
}
