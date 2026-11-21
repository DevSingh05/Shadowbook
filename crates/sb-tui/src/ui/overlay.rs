//! Windows over the screen: help, account and coin choosers, and the time prompt.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;

use super::{fill, popup, put, put_right};
use crate::app::{App, Overlay};
use crate::fmt::{float, short_addr, width};

/// Draws the open overlay within `area`.
pub fn draw(app: &App, buf: &mut Buffer, area: Rect) {
    match &app.overlay {
        None => {}
        Some(Overlay::Help) => help(app, buf, area),
        Some(Overlay::Accounts { selected }) => accounts(app, buf, area, *selected),
        Some(Overlay::Coins { selected }) => coins(app, buf, area, *selected),
        Some(Overlay::Jump { input, error }) => jump(app, buf, area, input, error.as_deref()),
    }
}

const KEYS: &[(&str, &str)] = &[
    ("space", "play / pause"),
    ("← →  h l", "step 1/240 of the session"),
    ("⇧← ⇧→  p n", "previous / next fill or annotation"),
    ("[  ]", "slower / faster playback"),
    ("g  G", "start / end"),
    ("tab ⇧tab", "cycle panels (↑↓ scroll fills and notes)"),
    ("a", "choose account"),
    ("c", "choose coin"),
    ("/", "jump to a time: 1:23  90s  +30s  09:43:27Z"),
    ("?", "this help"),
    ("q", "quit"),
];

fn help(app: &App, buf: &mut Buffer, area: Rect) {
    let t = &app.theme;
    let inner = popup(t, buf, area, 66, 24, "SCOPE · keys and colours");
    let mut y = inner.y;
    let line = |buf: &mut Buffer, y: &mut u16, f: &dyn Fn(&mut Buffer, u16)| {
        if *y < inner.bottom() {
            f(buf, *y);
        }
        *y += 1;
    };
    for (key, what) in KEYS {
        line(buf, &mut y, &|buf, y| {
            put(buf, inner.x, y, 13, key, t.popup.patch(t.focus));
            put(
                buf,
                inner.x + 13,
                y,
                inner.width.saturating_sub(13),
                what,
                t.popup,
            );
        });
    }
    y += 1;
    let legend: &[(&str, ratatui::style::Style, &str)] = &[
        (
            "●",
            t.purple,
            "purple  best so far (session high PnL, best fill)",
        ),
        ("●", t.green, "green   up: positive PnL"),
        ("●", t.yellow, "yellow  down: negative PnL"),
        ("▲▼", t.bid, "buys (teal) and sells (rose); ✕ liquidation"),
        (
            "~",
            t.prompt,
            "QUEUE~ CHURN~ fills are modelled from the mirrored",
        ),
        (
            "",
            t.prompt,
            "queue, not observed; TAKER fills crossed the book",
        ),
    ];
    for (glyph, style, what) in legend {
        line(buf, &mut y, &|buf, y| {
            put(buf, inner.x, y, 3, glyph, t.popup.patch(*style));
            put(
                buf,
                inner.x + 4,
                y,
                inner.width.saturating_sub(4),
                what,
                t.popup,
            );
        });
    }
    if y < inner.bottom() {
        put_right(
            buf,
            inner.x,
            inner.bottom() - 1,
            inner.width,
            "any key closes",
            t.popup.patch(t.dim),
        );
    }
}

fn list(
    app: &App,
    buf: &mut Buffer,
    area: Rect,
    title: &str,
    rows: &[(String, String)],
    selected: usize,
) {
    let t = &app.theme;
    let w = rows
        .iter()
        .map(|(a, b)| width(a) + width(b) + 4)
        .max()
        .unwrap_or(20)
        .max(width(title) + 6) as u16
        + 4;
    let h = rows.len() as u16 + 2;
    let inner = popup(t, buf, area, w, h, title);
    let room = inner.height as usize;
    let top = selected.saturating_sub(room.saturating_sub(1));
    for (i, (left, right)) in rows.iter().enumerate().skip(top).take(room) {
        let y = inner.y + (i - top) as u16;
        let style = if i == selected {
            t.popup_selected
        } else {
            t.popup
        };
        fill(
            buf,
            Rect {
                y,
                height: 1,
                ..inner
            },
            style,
        );
        put(buf, inner.x, y, inner.width, left, style);
        put_right(buf, inner.x, y, inner.width, right, style);
    }
}

fn accounts(app: &App, buf: &mut Buffer, area: Rect, selected: usize) {
    let m = &app.model;
    let rows: Vec<(String, String)> = m
        .accounts
        .iter()
        .map(|a| {
            let eq = m
                .equity_at(a, app.cursor_ms)
                .map_or("—".to_string(), |v| float(v, 2));
            (
                short_addr(a),
                format!("{} fills  {eq}", m.fills_of(a).count()),
            )
        })
        .collect();
    list(app, buf, area, "ACCOUNT  ↑↓ enter", &rows, selected);
}

fn coins(app: &App, buf: &mut Buffer, area: Rect, selected: usize) {
    let rows: Vec<(String, String)> = app
        .model
        .coins
        .iter()
        .map(|c| (c.clone(), String::new()))
        .collect();
    list(app, buf, area, "COIN  ↑↓ enter", &rows, selected);
}

fn jump(app: &App, buf: &mut Buffer, area: Rect, input: &str, error: Option<&str>) {
    let t = &app.theme;
    let inner = popup(t, buf, area, 56, 6, "JUMP TO");
    if inner.height == 0 {
        return;
    }
    put(buf, inner.x, inner.y, 2, "› ", t.popup.patch(t.focus));
    put(
        buf,
        inner.x + 2,
        inner.y,
        inner.width.saturating_sub(3),
        input,
        t.popup.patch(t.bright),
    );
    let cx = inner.x + 2 + width(input) as u16;
    put(buf, cx, inner.y, 1, "▏", t.popup.patch(t.accent));
    let (hint, style) = match error {
        Some(e) => (e, t.popup.patch(t.yellow)),
        None => (
            "1:23  90s  +30s  -1m  09:43:27Z  or unix ms",
            t.popup.patch(t.dim),
        ),
    };
    put(buf, inner.x, inner.y + 2, inner.width, hint, style);
}
