//! Colours: carbon greys, one accent red, and the timing screen's sector colours (purple for the
//! best so far, green for better, yellow for worse) for PnL. Everything comes from the fixed
//! part of the 256-colour palette, so the scope looks the same under any terminal theme.
//! `NO_COLOR` gives a monochrome theme told apart by bold, dim and reverse video.

use ratatui::style::{Color, Modifier, Style};

/// The styles the scope draws with.
#[derive(Clone, Debug)]
pub struct Theme {
    /// Draw with colour at all.
    pub color: bool,
    /// The screen.
    pub base: Style,
    /// Top and status bars.
    pub bar: Style,
    /// Key names in the status bar.
    pub bar_key: Style,
    /// Secondary text in the bars.
    pub bar_dim: Style,
    /// Ordinary text.
    pub text: Style,
    /// Brightest text: headline numbers.
    pub bright: Style,
    /// Labels, units, secondary text.
    pub dim: Style,
    /// Very faint: future part of a trace, empty lanes.
    pub faint: Style,
    /// The rule under an unfocused panel title.
    pub rule: Style,
    /// Panel title.
    pub title: Style,
    /// Focused panel title and its rule.
    pub focus: Style,
    /// Column headers.
    pub header: Style,
    /// The accent: cursor, brand, decisions.
    pub accent: Style,
    /// A highlighted row.
    pub raised: Style,
    /// Session best.
    pub purple: Style,
    /// Better / positive.
    pub green: Style,
    /// Worse / negative.
    pub yellow: Style,
    /// Bids and buys.
    pub bid: Style,
    /// Asks and sells.
    pub ask: Style,
    /// Liquidations and errors.
    pub alarm: Style,
    /// Observation notes.
    pub observation: Style,
    /// Prompt notes.
    pub prompt: Style,
    /// Response notes.
    pub response: Style,
    /// Overlay windows.
    pub popup: Style,
    /// Selected entry of an overlay.
    pub popup_selected: Style,
}

const CARBON: u8 = 233;
const SURFACE: u8 = 235;
const RAISED: u8 = 236;

fn fg(c: u8) -> Style {
    Style::default().fg(Color::Indexed(c))
}

impl Theme {
    /// The colour theme, or monochrome when `NO_COLOR` is set.
    pub fn detect() -> Self {
        if std::env::var("NO_COLOR").is_ok_and(|v| !v.is_empty()) {
            Self::monochrome()
        } else {
            Self::carbon()
        }
    }

    /// Dark carbon with a red accent.
    pub fn carbon() -> Self {
        let surface = Style::default()
            .fg(Color::Indexed(250))
            .bg(Color::Indexed(SURFACE));
        let bold = Modifier::BOLD;
        Theme {
            color: true,
            base: fg(252).bg(Color::Indexed(CARBON)),
            bar: surface,
            bar_key: surface.fg(Color::Indexed(203)).add_modifier(bold),
            bar_dim: surface.fg(Color::Indexed(244)),
            text: fg(252),
            bright: fg(255).add_modifier(bold),
            dim: fg(244),
            faint: fg(239),
            rule: fg(238),
            title: fg(246).add_modifier(bold),
            focus: fg(203).add_modifier(bold),
            header: fg(242),
            accent: fg(160).add_modifier(bold),
            raised: Style::default().bg(Color::Indexed(RAISED)),
            purple: fg(135).add_modifier(bold),
            green: fg(41),
            yellow: fg(220),
            bid: fg(73),
            ask: fg(174),
            alarm: fg(196).add_modifier(bold),
            observation: fg(146),
            prompt: fg(75),
            response: fg(117),
            popup: fg(252).bg(Color::Indexed(SURFACE)),
            popup_selected: fg(255).bg(Color::Indexed(88)).add_modifier(bold),
        }
    }

    /// No colour: bold, dim, underline and reverse video only.
    pub fn monochrome() -> Self {
        let base = Style::default();
        let bold = base.add_modifier(Modifier::BOLD);
        let dim = base.add_modifier(Modifier::DIM);
        let rev = base.add_modifier(Modifier::REVERSED);
        Theme {
            color: false,
            base,
            bar: rev,
            bar_key: rev.add_modifier(Modifier::BOLD),
            bar_dim: rev,
            text: base,
            bright: bold,
            dim,
            faint: dim,
            rule: dim,
            title: bold,
            focus: bold.add_modifier(Modifier::UNDERLINED),
            header: dim,
            accent: bold,
            raised: base.add_modifier(Modifier::UNDERLINED),
            purple: bold.add_modifier(Modifier::UNDERLINED),
            green: bold,
            yellow: base,
            bid: base,
            ask: base,
            alarm: bold.add_modifier(Modifier::REVERSED),
            observation: dim,
            prompt: base,
            response: base,
            popup: base,
            popup_selected: rev,
        }
    }

    /// The sector colour of a PnL value: purple for the best so far, green above zero, yellow
    /// below it, dim at zero.
    pub fn sector(&self, value: f64, best: Option<f64>) -> Style {
        const EPS: f64 = 1e-9;
        if value.abs() < 0.005 {
            self.dim
        } else if value > 0.0 && best.is_some_and(|b| value >= b - EPS) {
            self.purple
        } else if value > 0.0 {
            self.green
        } else {
            self.yellow
        }
    }
}
