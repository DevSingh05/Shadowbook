//! The equity trace: a braille line over the whole session, coloured by whether the account is
//! up (green) or down (yellow) on its start, greyed past the cursor, with fills marked on it.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;

use super::{placeholder, put, put_right, title_bar};
use crate::app::App;
use crate::fmt::{float, short_addr, width};

/// Braille dot bits by (column, row) within a cell.
const DOTS: [[u8; 4]; 2] = [[0x01, 0x02, 0x04, 0x40], [0x08, 0x10, 0x20, 0x80]];

/// Draws the equity panel.
pub fn equity(app: &App, buf: &mut Buffer, area: Rect, focused: bool) {
    let t = &app.theme;
    let m = &app.model;
    let Some(acct) = app.account() else {
        let inner = title_bar(t, buf, area, focused, "EQUITY", "");
        placeholder(buf, inner, "no accounts in this session", t.dim);
        return;
    };
    let series = m.equity_of(acct);
    let start = m.baseline_equity(acct, app.cursor_ms).unwrap_or(0.0);
    let (lo, hi) = series
        .iter()
        .fold((start, start), |(lo, hi), (_, v)| (lo.min(*v), hi.max(*v)));
    let now = m.equity_at(acct, app.cursor_ms);
    let right = match now {
        Some(_) => format!("high {}  low {}", float(hi, 2), float(lo, 2)),
        None => "account not open yet".to_string(),
    };
    let inner = title_bar(
        t,
        buf,
        area,
        focused,
        &format!("EQUITY  {}", short_addr(acct)),
        &right,
    );
    if inner.height < 2 || inner.width < 16 || series.is_empty() {
        placeholder(buf, inner, "no equity samples", t.dim);
        return;
    }
    // Pad the range so the trace does not touch the edges; a flat account still gets a scale.
    let pad = ((hi - lo) * 0.08).max(0.5);
    let (lo, hi) = (lo - pad, hi + pad);

    let labels = [float(hi, 2), float(start, 2), float(lo, 2)];
    let label_w = labels.iter().map(|l| width(l)).max().unwrap_or(0) as u16 + 1;
    let plot = Rect {
        x: inner.x + label_w + 1,
        width: inner.width.saturating_sub(label_w + 2),
        ..inner
    };
    if plot.width < 4 {
        return;
    }
    let (cols, rows) = (plot.width as usize, plot.height as usize);
    let (dot_w, dot_h) = (cols * 2, rows * 4);
    let to_dot_y = |v: f64| -> usize {
        let f = ((hi - v) / (hi - lo)).clamp(0.0, 1.0);
        ((f * (dot_h - 1) as f64).round() as usize).min(dot_h - 1)
    };
    let dot_time = |dx: usize| m.bucket_time(dx, dot_w);
    let col_of = |time: u64| m.bucket(time, cols);

    // Dots, as a step function of the samples.
    let mut cells = vec![0u8; cols * rows];
    let mut prev: Option<usize> = None;
    for dx in 0..dot_w {
        let Some(v) = m.equity_at(acct, dot_time(dx + 1).saturating_sub(1).max(m.start_ms)) else {
            prev = None;
            continue;
        };
        let y = to_dot_y(v);
        let (a, b) = match prev {
            Some(p) => (p.min(y), p.max(y)),
            None => (y, y),
        };
        for dy in a..=b {
            cells[(dy / 4) * cols + dx / 2] |= DOTS[dx % 2][dy % 4];
        }
        prev = Some(y);
    }

    let cursor_col = col_of(app.cursor_ms);
    let base_row = to_dot_y(start) / 4;
    for r in 0..rows {
        let y = plot.y + r as u16;
        for c in 0..cols {
            let x = plot.x + c as u16;
            let bits = cells[r * cols + c];
            let past = cursor_col.is_some_and(|cc| c <= cc);
            if bits != 0 {
                let ch = char::from_u32(0x2800 + u32::from(bits)).unwrap_or(' ');
                let style = if !past {
                    t.faint
                } else if m
                    .equity_at(acct, m.bucket_time(c + 1, cols).saturating_sub(1))
                    .is_some_and(|v| v < start)
                {
                    t.yellow
                } else {
                    t.green
                };
                put(buf, x, y, 1, ch.encode_utf8(&mut [0; 4]), style);
            } else if Some(c) == cursor_col {
                put(buf, x, y, 1, "│", t.accent);
            } else if r == base_row {
                put(buf, x, y, 1, "┄", t.rule);
            }
        }
    }

    // Fills on the trace.
    for f in m.fills_of(acct) {
        let (Some(c), Some(v)) = (col_of(f.time_ms), m.equity_at(acct, f.time_ms)) else {
            continue;
        };
        let r = to_dot_y(v) / 4;
        let past = cursor_col.is_some_and(|cc| c <= cc);
        let (glyph, style) = if f.buy {
            ("▲", t.bid)
        } else {
            ("▼", t.ask)
        };
        let style = if past { style } else { t.faint };
        put(buf, plot.x + c as u16, plot.y + r as u16, 1, glyph, style);
    }
    for l in m.liquidations.iter().filter(|l| l.account == acct) {
        if let (Some(c), Some(v)) = (col_of(l.time_ms), m.equity_at(acct, l.time_ms)) {
            let r = to_dot_y(v) / 4;
            put(buf, plot.x + c as u16, plot.y + r as u16, 1, "✕", t.alarm);
        }
    }

    // Axis labels: the top and bottom of the range, and the starting equity on its rule.
    put_right(buf, inner.x, inner.y, label_w, &labels[0], t.dim);
    put_right(buf, inner.x, inner.bottom() - 1, label_w, &labels[2], t.dim);
    let base_y = plot.y + base_row as u16;
    if base_y > inner.y && base_y + 1 < inner.bottom() {
        put_right(buf, inner.x, base_y, label_w, &labels[1], t.dim);
    }
    for y in inner.y..inner.bottom() {
        put(buf, inner.x + label_w, y, 1, "┤", t.rule);
    }

    // The value at the cursor, tagged at the cursor's height.
    if let (Some(cc), Some(v)) = (cursor_col, now) {
        let r = (to_dot_y(v) / 4) as u16;
        let tag = format!(" {} ", float(v, 2));
        let tw = width(&tag) as u16;
        let x = plot.x + cc as u16;
        let tx = if x + 2 + tw <= plot.right() {
            x + 2
        } else {
            x.saturating_sub(tw + 1).max(plot.x)
        };
        let ty = if r == 0 {
            plot.y + 1.min(plot.height - 1)
        } else {
            plot.y + r - 1
        };
        put(buf, tx, ty, tw, &tag, t.bright.patch(t.raised));
    }
}
