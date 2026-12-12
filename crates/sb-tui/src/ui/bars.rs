//! The top bar (session, coin, time, playback, equity) and the status bar (keys).

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Style;

use super::{fill, put};
use crate::app::App;
use crate::fmt::{float, offset, short_addr, signed_float, width};

type Span = (String, Style);

fn spans_width(spans: &[Span]) -> u16 {
    spans.iter().map(|(t, _)| width(t) as u16).sum()
}

fn draw_spans(buf: &mut Buffer, mut x: u16, y: u16, end: u16, spans: &[Span]) {
    for (text, style) in spans {
        if x >= end {
            break;
        }
        put(buf, x, y, end - x, text, *style);
        x += width(text) as u16;
    }
}

/// The top bar.
pub fn top(app: &App, buf: &mut Buffer, area: Rect) {
    let t = &app.theme;
    let bar = t.bar;
    fill(buf, area, bar);
    let m = &app.model;
    let sep = || (" │ ".to_string(), t.bar_dim);

    // Groups in order of importance; the least important are dropped first when narrow.
    let brand: Vec<Span> = vec![
        (" ◣ ".to_string(), bar.patch(t.accent)),
        ("SHADOWBOOK".to_string(), bar.patch(t.bright)),
        (" SCOPE".to_string(), t.bar_dim),
    ];
    let clock: Vec<Span> = vec![
        (
            format!(
                "T+{}",
                offset(app.cursor_ms - m.start_ms.min(app.cursor_ms))
            ),
            bar.patch(t.bright),
        ),
        (format!(" / {}", offset(m.span_ms())), t.bar_dim),
    ];
    let utc = vec![(format!("{}Z", crate::fmt::clock(app.cursor_ms)), t.bar_dim)];
    let (glyph, glyph_style) = if app.playing {
        ("▶", bar.patch(t.green))
    } else {
        ("❚❚", bar.patch(t.yellow))
    };
    let mut play: Vec<Span> = vec![
        (glyph.to_string(), glyph_style),
        (
            format!(" {}×", speed_label(app.speed())),
            bar.patch(t.bright),
        ),
    ];
    if app.live {
        play.push((
            if app.follow {
                "  ● LIVE"
            } else {
                "  ○ LIVE"
            }
            .to_string(),
            bar.patch(t.accent),
        ));
    }
    let coin = vec![(
        app.coin().unwrap_or("no coin").to_string(),
        bar.patch(t.bright),
    )];
    let session = vec![(m.session.id().to_string(), t.bar_dim)];

    // Right side: equity and PnL of the selected account.
    let mut right: Vec<Span> = Vec::new();
    if let Some(acct) = app.account() {
        let state_eq = app
            .cached_state()
            .and_then(|s| s.account(acct))
            .and_then(|a| rust_decimal::prelude::ToPrimitive::to_f64(&a.equity));
        if let (Some(eq), Some(start)) = (
            state_eq.or_else(|| m.equity_at(acct, app.cursor_ms)),
            m.baseline_equity(acct, app.cursor_ms),
        ) {
            let pnl = m.pnl(acct, app.cursor_ms, eq).unwrap_or_default();
            let best = m.peak_equity(acct, app.cursor_ms).map(|p| p - start);
            let style = bar.patch(t.sector(pnl, best));
            let pct = if start.abs() > f64::EPSILON {
                pnl / start * 100.0
            } else {
                0.0
            };
            right.push(("EQUITY ".to_string(), t.bar_dim));
            right.push((float(eq, 2), bar.patch(t.bright)));
            right.push(("  PnL ".to_string(), t.bar_dim));
            right.push((signed_float(pnl, 2), style));
            right.push((format!(" {}%", signed_float(pct, 2)), style));
            right.push((" ".to_string(), bar));
        }
    }

    let groups: Vec<&Vec<Span>> = vec![&brand, &coin, &clock, &play, &utc, &session];
    let right_w = spans_width(&right);
    let room = area.width.saturating_sub(right_w + 1);
    let mut left: Vec<Span> = Vec::new();
    for (i, g) in groups.iter().enumerate() {
        let mut candidate = left.clone();
        if i > 0 {
            candidate.push(sep());
        }
        candidate.extend(g.iter().cloned());
        if spans_width(&candidate) <= room {
            left = candidate;
        } else if i < 3 {
            // The brand, coin and time always show, cut if they must.
            left = candidate;
        }
    }
    draw_spans(buf, area.x, area.y, area.right(), &left);
    if spans_width(&left) + right_w < area.width {
        draw_spans(buf, area.right() - right_w, area.y, area.right(), &right);
    }
}

/// `0.25`, `1`, `20`.
pub fn speed_label(speed: f64) -> String {
    if speed.fract() == 0.0 {
        format!("{speed:.0}")
    } else {
        format!("{speed}")
    }
}

/// The status bar: a message or the selection on the left, keys on the right.
pub fn status(app: &App, buf: &mut Buffer, area: Rect, compact: bool) {
    let t = &app.theme;
    fill(buf, area, t.bar);
    let hints: &[(&str, &str)] = &[
        ("␣", "play"),
        ("←→", "step"),
        ("⇧←→", "jump"),
        ("[ ]", "speed"),
        ("tab", "panel"),
        ("a", "acct"),
        ("c", "coin"),
        ("/", "time"),
        ("?", "help"),
        ("q", "quit"),
    ];
    let hint_w = |h: &(&str, &str)| (width(h.0) + width(h.1) + 3) as u16;
    let left_text = match &app.message {
        Some(m) => m.clone(),
        None => {
            let m = &app.model;
            match app.account() {
                Some(_) if compact => "80x24 shows every panel".to_string(),
                Some(a) => format!(
                    "acct {} ({}/{}) · {} fills · {} notes",
                    short_addr(a),
                    app.account + 1,
                    m.accounts.len(),
                    m.fills_of(a).count(),
                    m.annotations_of(a).count(),
                ),
                None => "no accounts in this session".to_string(),
            }
        }
    };
    let left_style = if app.message.is_some() {
        t.bar.patch(t.yellow)
    } else {
        t.bar_dim
    };
    let budget = area
        .width
        .saturating_sub((width(&left_text) as u16 + 2).min(area.width / 2));
    // `?` and `q` always show; the others while there is room, in order.
    let tail = &hints[hints.len() - 2..];
    let mut used: u16 = tail.iter().map(hint_w).sum();
    let mut shown: Vec<&(&str, &str)> = Vec::new();
    for h in &hints[..hints.len() - 2] {
        if used + hint_w(h) <= budget {
            used += hint_w(h);
            shown.push(h);
        } else {
            break;
        }
    }
    shown.extend(tail.iter());
    let mut x = area.right().saturating_sub(used);
    // One blank cell between the message and the first key.
    let left_room = x.saturating_sub(area.x + 2);
    put(buf, area.x + 1, area.y, left_room, &left_text, left_style);
    for (key, label) in shown {
        put(
            buf,
            x,
            area.y,
            area.right().saturating_sub(x),
            key,
            t.bar_key,
        );
        x += width(key) as u16 + 1;
        put(buf, x, area.y, area.right().saturating_sub(x), label, t.bar);
        x += width(label) as u16 + 2;
    }
}
